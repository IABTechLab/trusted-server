mod analyzer;
pub(crate) mod browser_collector;
pub(crate) mod collector;
mod crawl_plan;
mod evidence;
mod gpt_slots;
mod page_patterns;
mod prebid_user_ids;
mod slot_toml;
mod unit_template;
mod validate;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use rand::RngCore as _;
use serde::Serialize;
use trusted_server_core::creative_opportunities::{
    CreativeOpportunitiesConfig, validate_page_pattern,
};
use url::Url;

use crate::commands::audit::ad_templates::{origin_changed, without_fragment};
use crate::commands::audit::collector::GenerateBrowserOpts;
use crate::commands::audit::generate::collector::AuditCollector;
use crate::commands::audit::generate::slot_toml::{
    render_slots, replace_key_in_section, resolve_network_id, splice_creative_slots, toml_string,
};
use crate::commands::config::init::EXAMPLE_CONFIG;
use crate::error::{CliResult, cli_error, report_error, toml_error_location};
use crate::fs_util::write_file_atomically;
use crate::prebid_bundle::PrebidUserIdModuleRegistry;

use analyzer::{analyze_collected_page, extract_gtm_container_id};

pub(crate) use browser_collector::DeviceProfile;
pub(crate) use crawl_plan::CrawlBudget;

/// Arguments for `ts audit generate <url>` — bootstraps draft Trusted Server
/// config and JavaScript asset audit files from a live page (issue #800).
#[derive(Debug, clap::Args)]
pub(crate) struct GenerateArgs {
    /// Public HTTP(S) URL to audit.
    pub(crate) url: String,
    /// JavaScript asset audit output path.
    #[arg(long)]
    pub(crate) js_assets: Option<std::path::PathBuf>,
    /// Draft Trusted Server config output path.
    #[arg(long)]
    pub(crate) config: Option<std::path::PathBuf>,
    /// Do not write the JavaScript asset audit file.
    #[arg(long)]
    pub(crate) no_js_assets: bool,
    /// Do not write the draft Trusted Server config file.
    #[arg(long)]
    pub(crate) no_config: bool,
    /// Overwrite existing output files.
    #[arg(long)]
    pub(crate) force: bool,
    /// Cookie to send with the page request, as `name=value`. Repeatable.
    /// Use to carry an existing session (e.g. a valid bot-protection clearance
    /// cookie) so the origin serves the real page instead of a challenge.
    #[arg(long = "cookie", value_name = "NAME=VALUE", value_parser = crate::commands::audit::parse_cookie)]
    pub(crate) cookies: Vec<(String, String)>,
    /// Browser and consent options shared with `ts audit ad-templates generate`.
    #[command(flatten)]
    pub(crate) browser: GenerateBrowserOpts,
}

const DEFAULT_JS_ASSETS_PATH: &str = "js-assets.toml";
const DEFAULT_CONFIG_PATH: &str = "trusted-server.toml";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AssetParty {
    FirstParty,
    ThirdParty,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct AuditedAsset {
    pub(crate) kind: String,
    pub(crate) url: String,
    pub(crate) host: String,
    pub(crate) party: AssetParty,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) integration: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DetectedIntegration {
    pub(crate) id: String,
    pub(crate) evidence: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct AuditArtifact {
    pub(crate) audited_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) page_title: Option<String>,
    pub(crate) js_asset_count: usize,
    pub(crate) third_party_asset_count: usize,
    /// Public application ID discovered in lockr page metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lockr_app_id: Option<String>,
    pub(crate) detected_integrations: Vec<DetectedIntegration>,
    pub(crate) assets: Vec<AuditedAsset>,
    pub(crate) warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AuditOutputs {
    pub(crate) artifact: AuditArtifact,
    /// Summary line for the Prebid User ID modules, when the page runs Prebid.
    pub(crate) prebid_user_id_summary: Option<String>,
    pub(crate) js_assets_toml: String,
    pub(crate) draft_config_toml: String,
    pub(crate) ad_slot_count: usize,
    pub(crate) js_asset_proxy_candidate_count: usize,
}

#[derive(Debug, Clone)]
struct DraftConfig {
    toml: String,
    js_asset_proxy_candidate_count: usize,
}

#[derive(Debug, Clone)]
struct JsAssetProxySection {
    toml: String,
    candidate_count: usize,
}

#[derive(Debug, Default)]
struct JsAssetProxySkipCounts {
    first_party: usize,
    malformed_url: usize,
    non_https: usize,
    duplicate_url: usize,
    non_script: usize,
}

#[derive(Debug)]
struct JsAssetProxyCandidate<'a> {
    origin_url: String,
    integration: Option<&'a str>,
}

trait OpaqueAssetPathGenerator {
    fn next_path(&mut self) -> String;
}

#[derive(Debug, Default)]
struct RandomOpaqueAssetPathGenerator;

impl OpaqueAssetPathGenerator for RandomOpaqueAssetPathGenerator {
    fn next_path(&mut self) -> String {
        let mut bytes = [0_u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        format!("/assets/{}.js", lowercase_hex(&bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AuditOutputPlan {
    js_assets_path: Option<PathBuf>,
    config_path: Option<PathBuf>,
}

pub(crate) fn run_generate(
    args: &GenerateArgs,
    collector: &dyn AuditCollector,
    out: &mut dyn Write,
) -> CliResult<()> {
    let target_url = parse_audit_url(&args.url)?;
    let plan = resolve_output_plan(args)?;
    let collected = collector.collect_page(&target_url, &args.cookies)?;
    let outputs = build_audit_outputs(&collected)?;
    let wrote_config = plan.config_path.is_some();
    let written = write_audit_outputs(&outputs, &plan)?;
    write_success_summary(&outputs, &written, wrote_config, out)
}

fn parse_audit_url(value: &str) -> CliResult<Url> {
    let url = Url::parse(value)
        .map_err(|error| report_error(format!("invalid audit URL `{value}`: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return cli_error(format!(
            "`ts audit` only supports http/https URLs, got `{}`",
            url.scheme()
        ));
    }
    Ok(url)
}

fn resolve_output_plan(args: &GenerateArgs) -> CliResult<AuditOutputPlan> {
    if args.no_js_assets && args.no_config {
        return cli_error("nothing to do: both --no-js-assets and --no-config were set");
    }

    let js_assets_path = if args.no_js_assets {
        None
    } else {
        Some(resolve_output_path(
            args.js_assets.as_deref(),
            DEFAULT_JS_ASSETS_PATH,
        )?)
    };
    let config_path = if args.no_config {
        None
    } else {
        Some(resolve_output_path(
            args.config.as_deref(),
            DEFAULT_CONFIG_PATH,
        )?)
    };

    if js_assets_path.is_some() && js_assets_path == config_path {
        return cli_error("audit output paths must be distinct");
    }

    for path in [&js_assets_path, &config_path].into_iter().flatten() {
        if path.exists() && !args.force {
            return cli_error(format!(
                "refusing to overwrite existing file `{}`; re-run with --force",
                path.display()
            ));
        }
    }

    Ok(AuditOutputPlan {
        js_assets_path,
        config_path,
    })
}

fn resolve_output_path(path: Option<&Path>, default: &str) -> CliResult<PathBuf> {
    let candidate = path.unwrap_or_else(|| Path::new(default));
    if candidate.is_absolute() {
        Ok(candidate.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .map_err(|error| report_error(format!("failed to read current directory: {error}")))?
            .join(candidate))
    }
}

fn build_audit_outputs(collected: &collector::CollectedPage) -> CliResult<AuditOutputs> {
    let artifact = analyze_collected_page(collected)?;
    let final_url = collected
        .final_url()
        .map_err(|error| report_error(format!("invalid final URL: {error}")))?;
    let js_assets_toml = toml::to_string_pretty(&artifact)
        .map_err(|error| report_error(format!("failed to serialize audit artifact: {error}")))?;
    let page_has_prebid = artifact
        .detected_integrations
        .iter()
        .any(|integration| integration.id == "prebid");
    let slots = gpt_slots::discover_gpt_slots(
        &collected.gpt_slots,
        &collected.network_requests,
        page_has_prebid,
    );
    let ad_slot_count = slots.slots.len();
    let draft = build_draft_config_with_generator(
        &final_url,
        &artifact,
        &slots,
        &mut RandomOpaqueAssetPathGenerator,
    )?;
    let registry = PrebidUserIdModuleRegistry::embedded()?;
    let user_id_modules = prebid_user_ids::detect_user_id_modules(
        &collected.prebid_user_ids,
        page_has_prebid,
        &registry,
    );
    let draft_config_toml = prebid_user_ids::apply_to_draft(&draft.toml, &user_id_modules)?;

    Ok(AuditOutputs {
        artifact,
        prebid_user_id_summary: user_id_modules.summary(),
        js_assets_toml,
        draft_config_toml,
        ad_slot_count,
        js_asset_proxy_candidate_count: draft.js_asset_proxy_candidate_count,
    })
}

fn write_audit_outputs(outputs: &AuditOutputs, plan: &AuditOutputPlan) -> CliResult<Vec<String>> {
    let selected_paths = [&plan.js_assets_path, &plan.config_path]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    for path in &selected_paths {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                report_error(format!(
                    "failed to create parent directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
    }

    let mut written_paths = Vec::new();
    if let Some(path) = &plan.js_assets_path {
        write_file_atomically(path, &outputs.js_assets_toml).map_err(|error| {
            report_error(format!(
                "failed to write JS asset audit {}: {error}",
                path.display()
            ))
        })?;
        written_paths.push(path.display().to_string());
    }
    if let Some(path) = &plan.config_path {
        write_file_atomically(path, &outputs.draft_config_toml).map_err(|error| {
            report_error(format!(
                "failed to write draft config {}: {error}",
                path.display()
            ))
        })?;
        written_paths.push(path.display().to_string());
    }

    Ok(written_paths)
}

fn write_success_summary(
    outputs: &AuditOutputs,
    written: &[String],
    wrote_config: bool,
    out: &mut dyn Write,
) -> CliResult<()> {
    let integrations = outputs
        .artifact
        .detected_integrations
        .iter()
        .map(|integration| integration.id.as_str())
        .collect::<Vec<_>>();
    let draft_note = if wrote_config {
        "\nDraft config: review before validation and push"
    } else {
        ""
    };
    let asset_proxy_note = if wrote_config && outputs.js_asset_proxy_candidate_count > 0 {
        format!(
            "{} disabled entries written to draft config",
            outputs.js_asset_proxy_candidate_count
        )
    } else if wrote_config {
        "none".to_string()
    } else {
        "not written (--no-config)".to_string()
    };
    writeln!(
        out,
        "Audited {}\nTitle: {}\nJS assets: {}\nThird-party assets: {}\nAd slots: {}\nDetected integrations: {}\nJS asset proxy candidates: {}\nWrote: {}{}",
        outputs.artifact.audited_url,
        outputs
            .artifact
            .page_title
            .as_deref()
            .unwrap_or("<unknown>"),
        outputs.artifact.js_asset_count,
        outputs.artifact.third_party_asset_count,
        outputs.ad_slot_count,
        if integrations.is_empty() {
            "none".to_string()
        } else {
            integrations.join(", ")
        },
        asset_proxy_note,
        if written.is_empty() {
            "none".to_string()
        } else {
            written.join(", ")
        },
        draft_note
    )
    .map_err(|error| report_error(format!("failed to write command output: {error}")))?;
    if let Some(summary) = &outputs.prebid_user_id_summary {
        writeln!(
            out,
            "Prebid User ID modules: {}",
            crate::ad_templates::output::escape_terminal_text(summary)
        )
        .map_err(|error| report_error(format!("failed to write command output: {error}")))?;
    }
    Ok(())
}

#[cfg(test)]
fn build_draft_config(
    target_url: &Url,
    artifact: &AuditArtifact,
    slots: &gpt_slots::DiscoveredSlots,
) -> CliResult<String> {
    build_draft_config_with_generator(
        target_url,
        artifact,
        slots,
        &mut RandomOpaqueAssetPathGenerator,
    )
    .map(|draft| draft.toml)
}

fn build_draft_config_with_generator(
    target_url: &Url,
    artifact: &AuditArtifact,
    slots: &gpt_slots::DiscoveredSlots,
    path_generator: &mut dyn OpaqueAssetPathGenerator,
) -> CliResult<DraftConfig> {
    let host = target_url
        .host_str()
        .ok_or_else(|| report_error("audited URL is missing a host"))?;
    let origin = target_url.origin().ascii_serialization();
    let mut draft = EXAMPLE_CONFIG.to_string();

    draft = replace_key_in_section(
        &draft,
        "publisher",
        "domain",
        &format!("domain = \"{host}\""),
    )?;
    draft = replace_key_in_section(
        &draft,
        "publisher",
        "cookie_domain",
        &format!("cookie_domain = \".{host}\""),
    )?;
    draft = replace_key_in_section(
        &draft,
        "publisher",
        "origin_url",
        &format!("origin_url = \"{origin}\""),
    )?;
    draft = replace_key_in_section(
        &draft,
        "publisher",
        "public_origin",
        &format!("public_origin = \"{origin}\""),
    )?;

    let detected = artifact
        .detected_integrations
        .iter()
        .map(|integration| integration.id.as_str())
        .collect::<BTreeSet<_>>();

    if detected.contains("gpt") {
        draft = replace_key_in_section(&draft, "integrations.gpt", "enabled", "enabled = true")?;
    }
    if detected.contains("datadome") {
        draft =
            replace_key_in_section(&draft, "integrations.datadome", "enabled", "enabled = true")?;
    }

    let asset_proxy_section = build_js_asset_proxy_section(artifact, path_generator)?;
    draft = replace_js_asset_proxy_section(&draft, &asset_proxy_section.toml)?;

    let mut manual_review = Vec::new();
    if detected.contains("google_tag_manager") {
        if let Some(gtm_id) = extract_gtm_container_id(artifact) {
            draft = replace_key_in_section(
                &draft,
                "integrations.google_tag_manager",
                "enabled",
                "enabled = true",
            )?;
            draft = replace_key_in_section(
                &draft,
                "integrations.google_tag_manager",
                "container_id",
                &format!("container_id = \"{gtm_id}\""),
            )?;
        } else {
            manual_review.push("google_tag_manager");
        }
    }

    if let Some(app_id) = &artifact.lockr_app_id {
        draft = draft.replacen(
            "# [integrations.lockr]\n# enabled = true\n# app_id = \"your-lockr-app-id\"",
            &format!(
                "# Enable lockr on staging and verify SDK/API behavior before production use.\n[integrations.lockr]\nenabled = false\napp_id = {}",
                toml_string(app_id),
            ),
            1,
        );
    }

    for integration in detected {
        if !matches!(integration, "gpt" | "datadome" | "google_tag_manager") {
            manual_review.push(integration);
        }
    }

    if !manual_review.is_empty() {
        if !draft.ends_with('\n') {
            draft.push('\n');
        }
        draft.push_str("\n# Audit findings requiring manual review\n");
        for integration in manual_review {
            draft.push_str(&format!(
                "# - Detected {integration}; review the corresponding [integrations.{integration}] section before enabling it.\n"
            ));
        }
    }

    if !slots.slots.is_empty() {
        if let Some(network_id) = &slots.gam_network_id {
            draft = replace_key_in_section(
                &draft,
                "creative_opportunities",
                "gam_network_id",
                &format!("gam_network_id = {}", toml_string(network_id)),
            )?;
        }
        draft.push_str(&render_discovered_slots(target_url, slots));
    }

    Ok(DraftConfig {
        toml: draft,
        js_asset_proxy_candidate_count: asset_proxy_section.candidate_count,
    })
}

fn build_js_asset_proxy_section(
    artifact: &AuditArtifact,
    path_generator: &mut dyn OpaqueAssetPathGenerator,
) -> CliResult<JsAssetProxySection> {
    let (candidates, skipped) = select_js_asset_proxy_candidates(artifact);
    let mut used_paths = BTreeSet::new();
    let mut toml = String::new();

    toml.push_str("[integrations.js_asset_proxy]\n");
    toml.push_str("enabled = false\n");
    toml.push_str("# Uncomment to override upstream cache headers for every asset below.\n");
    toml.push_str("# This replaces upstream directives, including private and no-store.\n");
    toml.push_str("# Use only when each asset's bytes are identical for every visitor.\n");
    toml.push_str("# cache_ttl_seconds = 3600\n");
    toml.push_str(
        "# Asset fetches use a fixed TrustedServer/1.0 User-Agent. Do not proxy assets\n",
    );
    toml.push_str(
        "# that vary by browser User-Agent or use integrity hashes for UA-specific bytes.\n\n",
    );
    toml.push_str("# Generated by `ts audit`; review before enabling.\n");
    toml.push_str(
        "# Audit note: some discovered scripts may be runtime-injected and may not appear\n",
    );
    toml.push_str(
        "# in origin HTML. JS Asset Proxy rewrites only matching script src URLs present in\n",
    );
    toml.push_str("# HTML processed by Trusted Server.\n");

    if candidates.is_empty() {
        toml.push_str(
            "# No eligible third-party HTTPS script assets were detected by `ts audit`.\n",
        );
    }

    for candidate in &candidates {
        let generated_path = generate_unique_asset_path(path_generator, &mut used_paths)?;
        toml.push('\n');
        toml.push_str("# Generated by `ts audit`; review before enabling.\n");
        if let Some(integration) = candidate.integration {
            let integration = sanitized_comment_value(integration);
            toml.push_str(&format!("# Detected integration: {integration}\n"));
            toml.push_str(&format!(
                "# Native integration may be preferable: [integrations.{integration}]\n"
            ));
        }
        toml.push_str("[[integrations.js_asset_proxy.assets]]\n");
        toml.push_str(&format!("path = {}\n", toml_string(&generated_path)));
        toml.push_str(&format!(
            "origin_url = {}\n",
            toml_string(&candidate.origin_url)
        ));
        if Url::parse(&candidate.origin_url).is_ok_and(|url| url.query().is_some()) {
            toml.push_str(
                "# This URL includes a query string and must remain stable for proxy matching.\n",
            );
        }
        toml.push_str("proxy = \"disabled\"\n");
    }

    append_js_asset_proxy_skip_comments(&mut toml, &skipped);
    toml.push('\n');

    Ok(JsAssetProxySection {
        toml,
        candidate_count: candidates.len(),
    })
}

fn select_js_asset_proxy_candidates(
    artifact: &AuditArtifact,
) -> (Vec<JsAssetProxyCandidate<'_>>, JsAssetProxySkipCounts) {
    let mut candidates = Vec::new();
    let mut skipped = JsAssetProxySkipCounts::default();
    let mut seen_origin_urls = BTreeSet::new();

    for asset in &artifact.assets {
        if asset.kind != "script" {
            skipped.non_script += 1;
            continue;
        }
        if asset.party != AssetParty::ThirdParty {
            skipped.first_party += 1;
            continue;
        }

        let Ok(url) = Url::parse(&asset.url) else {
            skipped.malformed_url += 1;
            continue;
        };
        if url.host_str().is_none() {
            skipped.malformed_url += 1;
            continue;
        }
        if url.scheme() != "https" {
            skipped.non_https += 1;
            continue;
        }

        let origin_url = url.to_string();
        if !seen_origin_urls.insert(origin_url.clone()) {
            skipped.duplicate_url += 1;
            continue;
        }

        candidates.push(JsAssetProxyCandidate {
            origin_url,
            integration: asset.integration.as_deref(),
        });
    }

    (candidates, skipped)
}

fn generate_unique_asset_path(
    path_generator: &mut dyn OpaqueAssetPathGenerator,
    used_paths: &mut BTreeSet<String>,
) -> CliResult<String> {
    for _ in 0..128 {
        let path = path_generator.next_path();
        if !is_valid_generated_asset_path(&path) {
            return cli_error(format!(
                "generated JS asset proxy path `{path}` is invalid; expected /assets/<hex>.js"
            ));
        }
        if used_paths.insert(path.clone()) {
            return Ok(path);
        }
    }

    cli_error("failed to generate a unique JS asset proxy path after 128 attempts")
}

fn is_valid_generated_asset_path(path: &str) -> bool {
    let Some(opaque_id) = path
        .strip_prefix("/assets/")
        .and_then(|value| value.strip_suffix(".js"))
    else {
        return false;
    };

    !opaque_id.is_empty()
        && opaque_id
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
}

fn replace_js_asset_proxy_section(document: &str, replacement: &str) -> CliResult<String> {
    let lines = document.lines().collect::<Vec<_>>();
    let start = lines
        .iter()
        .position(|line| line.trim() == "[integrations.js_asset_proxy]")
        .ok_or_else(|| {
            report_error(
                "failed to update starter config because section `[integrations.js_asset_proxy]` was not found",
            )
        })?;
    let mut end = start + 1;

    while end < lines.len() {
        let trimmed = lines[end].trim();
        if trimmed.starts_with('[')
            && trimmed.ends_with(']')
            && trimmed != "[[integrations.js_asset_proxy.assets]]"
        {
            break;
        }
        end += 1;
    }

    // Blank lines and comments directly above the next section header document
    // that section, not this one, so leave them in the draft.
    while end > start + 1 {
        let trimmed = lines[end - 1].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            end -= 1;
        } else {
            break;
        }
    }

    let mut output_lines = Vec::new();
    output_lines.extend_from_slice(&lines[..start]);
    output_lines.extend(replacement.trim_end_matches('\n').lines());
    if end < lines.len() && !lines[end].trim().is_empty() {
        output_lines.push("");
    }
    output_lines.extend_from_slice(&lines[end..]);

    let mut output = output_lines.join("\n");
    if document.ends_with('\n') {
        output.push('\n');
    }
    Ok(output)
}

fn append_js_asset_proxy_skip_comments(toml: &mut String, skipped: &JsAssetProxySkipCounts) {
    if skipped.first_party == 0
        && skipped.malformed_url == 0
        && skipped.non_https == 0
        && skipped.duplicate_url == 0
        && skipped.non_script == 0
    {
        return;
    }

    toml.push('\n');
    toml.push_str("# Skipped JS Asset Proxy audit candidates:\n");
    append_skip_count(toml, skipped.first_party, "first-party script");
    append_skip_count(toml, skipped.malformed_url, "malformed script URL");
    append_skip_count(toml, skipped.non_https, "non-HTTPS third-party script");
    append_skip_count(toml, skipped.duplicate_url, "duplicate script URL");
    append_skip_count(toml, skipped.non_script, "non-script asset");
}

fn append_skip_count(toml: &mut String, count: usize, label: &str) {
    if count == 0 {
        return;
    }

    let plural = if count == 1 { "" } else { "s" };
    toml.push_str(&format!("# - {count} {label}{plural}\n"));
}

fn sanitized_comment_value(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn lowercase_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

/// Renders discovered GPT slots as appended `[[creative_opportunities.slot]]`
/// tables. Page patterns default to the audited path and are flagged for review.
fn render_discovered_slots(target_url: &Url, slots: &gpt_slots::DiscoveredSlots) -> String {
    let path = target_url.path();
    let page_pattern = if path.is_empty() { "/" } else { path };

    let mut out = String::from(
        "\n# Slots discovered from live GPT ad requests during the audit.\n\
         # Review page_patterns and formats before validating/pushing.\n",
    );
    for slot in &slots.slots {
        let formats = slot
            .formats
            .iter()
            .map(|(width, height)| format!("{{ width = {width}, height = {height} }}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "\n[[creative_opportunities.slot]]\n\
             id = {id}\n\
             div_id = {div_id}\n\
             gam_unit_path = {gam_unit_path}\n\
             page_patterns = [{page_pattern}]\n\
             formats = [{formats}]\n",
            id = toml_string(&slot.id),
            div_id = toml_string(&slot.div_id),
            gam_unit_path = toml_string(&slot.gam_unit_path),
            page_pattern = toml_string(page_pattern),
        ));
        if slot.has_prebid {
            out.push_str("[creative_opportunities.slot.providers.prebid]\nbidders = {}\n");
        }
    }
    out
}

/// Everything one `ts audit ad-templates generate` invocation needs.
pub(crate) struct UpdateSlotsRequest<'a> {
    /// Page URL to start from; also bounds the crawl to its origin.
    pub(crate) url: &'a str,
    /// Operator config to rewrite in place.
    pub(crate) config_path: &'a Path,
    /// The config's current `[creative_opportunities]`, when it has one.
    pub(crate) existing_creative: Option<&'a CreativeOpportunitiesConfig>,
    /// Explicit `--page-pattern` values. When non-empty these apply to every
    /// slot and pattern inference is skipped entirely.
    pub(crate) page_patterns: &'a [String],
    /// Replace existing slots rather than merging into them.
    pub(crate) replace: bool,
    /// Cookies to carry into the crawl.
    pub(crate) cookies: &'a [(String, String)],
    /// Print the candidate instead of writing it.
    pub(crate) dry_run: bool,
    /// Apply a changed candidate without prompting (`--yes`).
    pub(crate) yes: bool,
    /// Whether an operator can see the confirmation prompt and answer it.
    pub(crate) interactive: bool,
    /// Whether the crawl used the deterministic scroll pass.
    pub(crate) scroll: bool,
    /// Crawl bounds.
    pub(crate) budget: crawl_plan::CrawlBudget,
}

/// Share of crawled pages that may yield no slots before the run is refused.
///
/// A bot-protection challenge serves an interstitial that loads fine and
/// contains no ad stack, so it looks like a page with no slots. Writing a config
/// from a crawl that was mostly challenges would silently narrow the operator's
/// slot set; refusing is the safer failure.
const MAX_EMPTY_PAGE_SHARE: f64 = 0.25;

/// Runs `ts audit ad-templates generate`: crawl the site's sections, reconcile
/// what each slot looked like across them, infer a `{section}` ad-unit template
/// where the evidence proves one, preview the managed-field diff, and rewrite
/// the config's slot array in place once the change is approved.
///
/// # Errors
///
/// Returns an error when the config cannot be read, the root page cannot be
/// collected, no slots are discovered, too many pages came back empty, the
/// pages disagree about the GAM network id, or the resulting config would not
/// load. A changed candidate also fails without being written when the
/// operator declines it (including an empty line, EOF, or an answer that is
/// not UTF-8), when the run is not interactive and `--yes` was not given, or
/// when the config changed during the crawl or while the prompt was open.
pub(crate) fn run_update_slots(
    request: &UpdateSlotsRequest<'_>,
    collectors: &[(&str, &dyn AuditCollector)],
    out: &mut dyn Write,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
) -> CliResult<()> {
    let Some((first_label, first_collector)) = collectors.first() else {
        return cli_error("no device profile was selected to audit with");
    };
    let target_url = parse_audit_url(request.url)?;
    let existing = fs::read_to_string(request.config_path).map_err(|error| {
        report_error(format!(
            "failed to read config {}: {error}",
            request.config_path.display()
        ))
    })?;

    let mut table = evidence::EvidenceTable::default();
    let mut notes = Vec::new();
    let mut root_url = target_url.clone();
    let mut planned = None;
    let mut fold_error = None;

    {
        let mut progress_writer = CollectionProgressWriter {
            out: err,
            profile_label: first_label,
        };
        let mut report_progress =
            |progress: collector::CollectionProgress<'_>| progress_writer.write(progress);
        first_collector.collect_site(
            &target_url,
            request.cookies,
            &mut report_progress,
            &mut |_, root| {
                root_url = root.final_url().unwrap_or_else(|_| target_url.clone());
                if origin_changed(&target_url, &root_url) {
                    // Origins only: the origin is what the refusal is about, and
                    // a full URL would echo any `user:password@` the operator
                    // passed into stderr.
                    return cli_error(format!(
                        "refusing cross-origin root redirect from {} to {}; the requested origin is the audit and cookie trust boundary",
                        target_url.origin().ascii_serialization(),
                        root_url.origin().ascii_serialization()
                    ));
                }
                let plan = crawl_plan::plan_crawl(
                    &root_url,
                    &root.links,
                    &root.sitemap_locs,
                    request.budget,
                );
                let targets = plan.targets();
                planned = Some(plan);
                Ok(targets)
            },
            &mut |url, collected| {
                match collected {
                    Ok(page) => {
                        let final_url = page.final_url().unwrap_or_else(|_| url.clone());
                        // The requested origin is the trust boundary for every
                        // page, not just the root: a section page that redirects
                        // away would otherwise contribute foreign slots, formats
                        // and ad-unit paths to the generated config.
                        if origin_changed(&target_url, &final_url) {
                            notes.push(format!(
                                "skipped `{}` on {first_label}: it left the audited origin for {}",
                                url.path(),
                                final_url.origin().ascii_serialization()
                            ));
                            return Ok(collector::ControlFlow::Continue);
                        }
                        if let Err(error) =
                            fold_collected(
                                &mut table,
                                &final_url,
                                &page,
                                first_label,
                                &mut notes,
                            )
                        {
                            fold_error = Some(error);
                            return Ok(collector::ControlFlow::Stop);
                        }
                    }
                    Err(error) => {
                        // Root collection failure prevents planning. Preserve its
                        // cause instead of replacing it with a missing-root error.
                        if url == &target_url {
                            fold_error = Some(error);
                            return Ok(collector::ControlFlow::Stop);
                        }
                        // Path only, like the progress lines: a planned target
                        // still carries the origin and any userinfo.
                        notes.push(format!(
                            "skipped `{}` on {first_label}: {error}",
                            url.path()
                        ));
                    }
                }
                Ok(collector::ControlFlow::Continue)
            },
        )?;
    }
    if let Some(error) = fold_error {
        return Err(error);
    }
    let plan = planned.ok_or_else(|| {
        report_error(format!(
            "the {first_label} browser session did not produce a root page"
        ))
    })?;
    notes.extend(plan.notes.iter().cloned());
    // Fragments never reach the server, so only a difference the origin acted on
    // counts as a redirect worth reporting.
    if without_fragment(&root_url) != without_fragment(&target_url) {
        notes.push(format!(
            "followed a root redirect from `{}{}` to `{}{}`; slots and page patterns are derived from the final URL",
            target_url.origin().ascii_serialization(),
            target_url.path(),
            root_url.origin().ascii_serialization(),
            root_url.path()
        ));
    }

    // Every profile walks the same pages into the same table. When two profiles
    // disagree about a slot's ad-unit path, that shows up as two observations of
    // one page, which inference already refuses to represent.
    for (label, collector) in collectors.iter().skip(1) {
        let mut progress_writer = CollectionProgressWriter {
            out: err,
            profile_label: label,
        };
        let successful_pages = crawl_sections(
            *collector,
            &root_url,
            &plan,
            request.cookies,
            &mut table,
            &mut notes,
            &mut progress_writer,
        )?;
        if successful_pages == 0 {
            return cli_error(format!(
                "the selected {label} device profile did not collect any required page; refusing to generate from incomplete profile coverage"
            ));
        }
    }
    if collectors.len() > 1 {
        notes.push(format!(
            "audited {} device profile(s): {}",
            collectors.len(),
            collectors
                .iter()
                .map(|(label, _)| *label)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // Emit what the crawl learned before any refusal below can return early.
    // The guards exist precisely for runs that went wrong, so that is when the
    // per-page reasons matter most.
    emit_notes(err, &mut notes)?;

    if table.is_empty() {
        return cli_error(format!(
            "no ad-template slots were discovered on any of the {} crawled page(s); \
             see the notes above for what each page reported",
            table.pages().len()
        ));
    }
    guard_challenge_rate(&table)?;

    let discovered_network_id = table.network_id()?;
    let network_id = resolve_network_id(
        request.existing_creative,
        discovered_network_id.as_deref(),
        request.replace,
    );

    // Templating needs a network id to bind `{network_id}` against; without one
    // every path stays literal.
    let inference = network_id
        .as_deref()
        .map(|id| unit_template::infer_unit_templates(&table, id));
    if let Some(outcome) = &inference {
        notes.extend(outcome.diagnostics.iter().cloned());
    }
    let policy = inference
        .as_ref()
        .and_then(|outcome| outcome.policy.clone());
    validate_merge_policy(request.existing_creative, policy.as_ref(), request.replace)?;

    // Slots that are one placement wearing a per-render div id cannot be
    // written: the ids never match at runtime. Report them so the operator can
    // add the placement once with a prefix they know is stable.
    let fragmented = table.fragmented_slots();
    for group in &fragmented {
        let suggestion = group.suggested_prefix.as_deref().map_or_else(
            || "no stable prefix was shared".to_string(),
            |prefix| format!("they share the prefix `{prefix}`"),
        );
        notes.push(format!(
            "skipped {} slot(s) that look like one placement under a per-render div id on \
             `{}` ({}); {suggestion}. Add it once by hand with a div_id prefix that is \
             stable across renders",
            group.div_ids.len(),
            group.unit_path,
            group.div_ids.join(", "),
        ));
    }

    let slots = build_render_slots(
        &table,
        inference.as_ref(),
        policy.as_ref(),
        request,
        plan.section_segment,
        &fragmented,
        &mut notes,
    )?;
    let observed_div_ids = table
        .observed_div_ids()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let observed_literals = table
        .observed_literals()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let (merged, merge_diagnostics) = slot_toml::merge_render_slots_with_observed_diagnostics(
        request.existing_creative,
        slots,
        &observed_div_ids,
        &observed_literals,
        request.replace,
    );
    notes.extend(merge_diagnostics.notes);
    if !merge_diagnostics.unobserved_existing_slot_ids.is_empty() {
        let slot_ids = merge_diagnostics.unobserved_existing_slot_ids.join(", ");
        let follow_up = if request.scroll {
            "Re-run with broader page/profile coverage; `--replace` prunes them but also discards every hand-written field on the slots the run did rediscover."
        } else {
            "Re-run with broader coverage or --scroll; `--replace` prunes them but also discards every hand-written field on the slots the run did rediscover."
        };
        notes.push(format!(
            "preserved {} configured slot(s) not observed during this crawl: {slot_ids}. {follow_up}",
            merge_diagnostics.unobserved_existing_slot_ids.len(),
        ));
    }
    if merged.is_empty() {
        emit_notes(err, &mut notes)?;
        return cli_error(
            "refusing to write zero generated slots after the crawl discovered slot evidence; review the refused-slot notes and keep the existing configuration",
        );
    }
    let rendered_slots = render_slots(&merged);
    let updated = splice_creative_slots(
        &existing,
        &slot_toml::CreativeSectionKeys {
            network_id: network_id.as_deref(),
            section_root: policy.as_ref().map(|policy| policy.section_root.as_str()),
            section_segment: policy.as_ref().map(|policy| policy.section_segment),
        },
        &rendered_slots,
    )?;

    // Everything above is derived from a live, page-controlled ad stack, so the
    // candidate has to clear the runtime's own load path before it can replace
    // the operator's file. This runs on the dry-run path too — otherwise "the
    // preview looked fine" would not be evidence that the config loads.
    notes.extend(validate::check_candidate(&updated, &existing)?);

    emit_notes(err, &mut notes)?;
    // The "now uses" deploy-order note describes the config as written, so it
    // is held back until the candidate is the config (or is only being
    // previewed); a changed candidate's preview carries a conditionally worded
    // warning instead (see `PREVIEW_TEMPLATE_NOTE`).
    let uses_template = policy.is_some();

    let old_managed = managed_creative_projection(&existing)?;
    let new_managed = managed_creative_projection(&updated)?;
    if old_managed == new_managed {
        // Stdout is the diff surface, so an English sentence there would
        // break a redirected `--dry-run`; an empty diff is the stdout answer.
        // Outside a dry run there is nothing to confirm, and rewriting the file
        // would only churn its formatting.
        let message = if request.dry_run {
            "No managed creative-opportunity changes.".to_string()
        } else {
            format!(
                "No managed creative-opportunity changes; {} left unchanged.",
                request.config_path.display()
            )
        };
        writeln!(err, "{message}")
            .map_err(|error| report_error(format!("failed to write preview output: {error}")))?;
        return emit_template_note(err, uses_template);
    }
    let diff = managed_diff(&old_managed, &new_managed);
    if request.dry_run {
        emit_template_note(err, uses_template)?;
        writeln!(out, "{diff}")
            .map_err(|error| report_error(format!("failed to write preview diff: {error}")))?;
        return Ok(());
    }
    // Checked before asking too, so the operator is not asked to approve a
    // write that is already certain to be refused.
    ensure_config_unchanged(request.config_path, &existing)?;
    confirm_config_write(request, &diff, uses_template, err, input)?;
    ensure_config_unchanged(request.config_path, &existing)?;
    // A writer could still land between this check and the rename below. That
    // window is microseconds against a browser crawl's minutes, and the rename
    // is atomic, so the loser of the race loses a whole write rather than half
    // of one. Closing it properly would need file locking the operator's editor
    // does not take part in.
    write_file_atomically(request.config_path, &updated).map_err(|error| {
        report_error(format!(
            "failed to write config {}: {error}",
            request.config_path.display()
        ))
    })?;
    emit_template_note(err, uses_template)?;
    writeln!(
        out,
        "Wrote {} slot(s) to {} ({} slot(s) seen across {} page(s))",
        merged.len(),
        request.config_path.display(),
        table.slot_count(),
        table.pages().len(),
    )
    .map_err(|error| report_error(format!("failed to write command output: {error}")))
}

/// Warns that a `{section}` template config needs a template-aware binary
/// deployed first, when `uses_template` is set.
///
/// # Errors
///
/// Returns an error when the note cannot be written.
fn emit_template_note(err: &mut dyn Write, uses_template: bool) -> CliResult<()> {
    if !uses_template {
        return Ok(());
    }
    writeln!(
        err,
        "note: this config now uses a {{section}} ad-unit template. Deploy a \
         template-aware binary BEFORE pushing it, and do not roll that binary \
         back while this config is live — an older binary rejects the whole \
         config and serves an error on every route."
    )
    .map_err(|error| report_error(format!("failed to write command output: {error}")))
}

/// Renders the zero-context unified diff between two managed projections.
fn managed_diff(old_managed: &str, new_managed: &str) -> String {
    similar::TextDiff::from_lines(old_managed, new_managed)
        .unified_diff()
        .context_radius(0)
        .header(
            "configured creative opportunities",
            "generated creative opportunities",
        )
        .to_string()
}

/// Refuses the write when the config no longer matches the copy the candidate
/// was built from.
///
/// # Errors
///
/// Returns an error when the config cannot be re-read or has changed.
fn ensure_config_unchanged(config_path: &Path, existing: &str) -> CliResult<()> {
    let current = fs::read_to_string(config_path).map_err(|error| {
        report_error(format!(
            "failed to re-read config {} before writing: {error}",
            config_path.display()
        ))
    })?;
    if current != existing {
        return cli_error(format!(
            "refusing to overwrite {} because it changed during the browser audit or while awaiting confirmation; re-run against the current file",
            config_path.display()
        ));
    }
    Ok(())
}

/// Deploy-order warning shown in the preview of a `{section}` candidate,
/// worded for a write that has not happened yet.
const PREVIEW_TEMPLATE_NOTE: &str = "note: this candidate uses a {section} ad-unit \
     template; deploy a template-aware binary BEFORE pushing the config.";

/// Previews a changed candidate on `err` and requires approval to write it.
///
/// `--yes` approves without reading `input`. Otherwise an operator at a
/// terminal must answer `y` or `yes`; any other answer, including an empty
/// line, bytes that are not UTF-8, or EOF, declines. Without a terminal the run
/// fails instead of guessing.
///
/// # Errors
///
/// Returns an error when the operator declines, when the run is not interactive
/// and `--yes` was not given, or when the preview or the answer cannot be
/// written or read.
fn confirm_config_write(
    request: &UpdateSlotsRequest<'_>,
    diff: &str,
    uses_template: bool,
    err: &mut dyn Write,
    input: &mut dyn BufRead,
) -> CliResult<()> {
    let path = request.config_path.display();
    let write_error =
        |error: std::io::Error| report_error(format!("failed to write confirmation: {error}"));
    writeln!(
        err,
        "Changes to managed creative-opportunity fields in {path}:"
    )
    .map_err(write_error)?;
    // Slot ids, div ids and unit paths come from the audited page. Escaped
    // per line (the helper would also escape the newlines), so bidi overrides
    // and control sequences cannot reorder or hide what is being approved.
    for line in diff.lines() {
        writeln!(
            err,
            "{}",
            crate::ad_templates::output::escape_terminal_text(line)
        )
        .map_err(write_error)?;
    }
    // Shown before the question rather than only after the write, because the
    // deploy order is what the operator has to weigh before approving.
    if uses_template {
        writeln!(err, "{PREVIEW_TEMPLATE_NOTE}").map_err(write_error)?;
    }
    if request.replace {
        writeln!(
            err,
            "warning: --replace discards every configured slot this crawl did not observe, \
             and every hand-written field on the slots it did rediscover."
        )
        .map_err(write_error)?;
    }
    if request.yes {
        return Ok(());
    }
    if !request.interactive {
        return cli_error(format!(
            "refusing to update {path} without confirmation because stdin or stderr is not a terminal; re-run with --yes to apply these changes, or with --dry-run to preview only"
        ));
    }
    write!(err, "Apply these changes to {path}? [y/N] ").map_err(write_error)?;
    err.flush().map_err(write_error)?;
    // Bytes rather than a `String`, so an answer that is not UTF-8 is a
    // decline instead of a read failure.
    let mut answer = Vec::new();
    input
        .read_until(b'\n', &mut answer)
        .map_err(|error| report_error(format!("failed to read confirmation: {error}")))?;
    let answer = answer.trim_ascii().to_ascii_lowercase();
    if answer != b"y" && answer != b"yes" {
        return cli_error(format!("not applied; {path} left unchanged"));
    }
    Ok(())
}

/// Renders only fields managed by ad-template generation, excluding secrets and
/// unrelated operator configuration from the previewed diff.
fn managed_creative_projection(document: &str) -> CliResult<String> {
    let value = toml::from_str::<toml::Value>(document).map_err(|error| {
        report_error(format!(
            "failed to parse config for the managed-field diff{}",
            toml_error_location(document, error.span())
        ))
    })?;
    let creative = value
        .get("creative_opportunities")
        .and_then(toml::Value::as_table);
    let mut managed = toml::map::Map::new();
    if let Some(creative) = creative {
        for key in ["gam_network_id", "section_root", "section_segment", "slot"] {
            if let Some(value) = creative.get(key) {
                managed.insert(key.to_string(), value.clone());
            }
        }
    }
    let mut root = toml::map::Map::new();
    root.insert(
        "creative_opportunities".to_string(),
        toml::Value::Table(managed),
    );
    toml::to_string_pretty(&toml::Value::Table(root))
        .map_err(|error| report_error(format!("failed to render dry-run projection: {error}")))
}

/// A page carrying fewer scripts than this is not a real publisher page.
///
/// A production page runs dozens: the ad stack, analytics, consent, and the
/// site's own bundles. A bot-protection interstitial runs its own challenge
/// script and little else.
const INTERSTITIAL_SCRIPT_CEILING: usize = 3;

/// Whether a page that loaded successfully is nonetheless not the real page.
///
/// Bot protection commonly answers with **200** and a challenge document rather
/// than a 4xx, so status-code checks pass and the page simply appears to have no
/// ad stack. Left unexplained, that is indistinguishable from a publisher who
/// genuinely runs no ads on that page — and the operator's next move is entirely
/// different in each case.
fn looks_like_an_interstitial(artifact: &AuditArtifact) -> Option<String> {
    if artifact.js_asset_count > INTERSTITIAL_SCRIPT_CEILING
        || !artifact.detected_integrations.is_empty()
    {
        return None;
    }
    Some(format!(
        "the page returned successfully but carried only {} script(s) and no recognised \
         integrations, which is the shape of a bot-protection challenge rather than the \
         real page. Supply a current --cookie for the origin",
        artifact.js_asset_count
    ))
}

/// Writes and clears the pending notes, so each is reported exactly once.
fn emit_notes(out: &mut dyn Write, notes: &mut Vec<String>) -> CliResult<()> {
    for note in notes.drain(..) {
        writeln!(
            out,
            "note: {}",
            crate::ad_templates::output::escape_terminal_text(&note)
        )
        .map_err(|error| report_error(format!("failed to write command output: {error}")))?;
    }
    Ok(())
}

/// Writes one immediately visible, profile-aware crawl progress line.
fn write_collection_progress(
    out: &mut dyn Write,
    profile_label: &str,
    progress: collector::CollectionProgress<'_>,
) -> CliResult<()> {
    let line = match progress {
        collector::CollectionProgress::Launching => {
            format!("Auditing {profile_label}: launching browser")
        }
        collector::CollectionProgress::Loading {
            current,
            total,
            url,
        } => {
            let path = if url.path().is_empty() {
                "/"
            } else {
                url.path()
            };
            let path = crate::ad_templates::output::escape_terminal_text(path);
            let total = total.map_or_else(|| "?".to_string(), |total| total.to_string());
            format!("Auditing {profile_label} [{current}/{total}]: {path}")
        }
        collector::CollectionProgress::Planning => {
            format!("Auditing {profile_label}: planning site crawl")
        }
        collector::CollectionProgress::Finalizing => {
            format!("Auditing {profile_label}: finalizing browser session")
        }
    };
    writeln!(out, "{line}")
        .map_err(|error| report_error(format!("failed to write audit progress: {error}")))?;
    out.flush()
        .map_err(|error| report_error(format!("failed to flush audit progress: {error}")))
}

struct CollectionProgressWriter<'a> {
    out: &'a mut dyn Write,
    profile_label: &'a str,
}

impl CollectionProgressWriter<'_> {
    fn write(&mut self, progress: collector::CollectionProgress<'_>) -> CliResult<()> {
        write_collection_progress(self.out, self.profile_label, progress)
    }
}

/// Discovers a collected page's slots and folds them into `table`.
///
/// Per-page collector warnings are appended to `notes`. They carry the reason a
/// page came back without slots — a non-2xx main document, a navigation that
/// never settled — which is the difference between "this publisher has no ad
/// stack here" and "bot protection served a challenge". Dropping them leaves
/// the operator with a refusal and no way to act on it.
fn fold_collected(
    table: &mut evidence::EvidenceTable,
    url: &Url,
    collected: &collector::CollectedPage,
    profile_label: &str,
    notes: &mut Vec<String>,
) -> CliResult<()> {
    // `analyze_collected_page` already carries the collector's warnings forward,
    // so this is the complete set, not a second copy.
    let artifact = analyze_collected_page(collected)?;
    for warning in &artifact.warnings {
        // Lockr app IDs only feed the `ts audit generate` draft. Slot generation
        // writes no lockr settings, so the conflict is not actionable here.
        if warning == analyzer::LOCKR_APP_ID_CONFLICT_WARNING {
            continue;
        }
        // The consent stub is a property of the run, not of this page. Scoping it
        // to a path and repeating it per page and profile buries the per-page
        // diagnostics an operator is reading these notes for.
        let note = if warning == collector::CONSENT_STUB_WARNING {
            warning.clone()
        } else {
            format!("`{}` on {profile_label}: {warning}", url.path())
        };
        if !notes.contains(&note) {
            notes.push(note);
        }
    }
    if let Some(reason) = looks_like_an_interstitial(&artifact) {
        notes.push(format!("`{}` on {profile_label}: {reason}", url.path()));
    }
    let page_has_prebid = artifact
        .detected_integrations
        .iter()
        .any(|integration| integration.id == "prebid");
    let discovered = gpt_slots::discover_gpt_slots(
        &collected.gpt_slots,
        &collected.network_requests,
        page_has_prebid,
    );
    for warning in &discovered.warnings {
        if !notes.contains(warning) {
            notes.push(warning.clone());
        }
    }
    table.fold_page(url.path(), &discovered);
    Ok(())
}

/// Walks the planned section pages, folding each into `table`.
///
/// A page that fails to collect is recorded as a note rather than aborting: on a
/// multi-section crawl one blocked or slow page should not discard the sections
/// that did work. The empty-page guard afterwards catches the case where enough
/// of them failed that the result is untrustworthy.
fn crawl_sections(
    collector: &dyn AuditCollector,
    root_url: &Url,
    plan: &crawl_plan::CrawlPlan,
    cookies: &[(String, String)],
    table: &mut evidence::EvidenceTable,
    notes: &mut Vec<String>,
    progress_writer: &mut CollectionProgressWriter<'_>,
) -> CliResult<usize> {
    let additional_targets = plan.targets();
    if additional_targets.is_empty() {
        notes.push(
            "no additional site sections were discovered, so only the requested page was \
             audited; pass explicit --page-pattern values or more URLs to widen coverage"
                .to_string(),
        );
    }
    // The root is deliberately part of every profile's shared batch: browser
    // clearance/session state established there then carries into section pages.
    let mut targets = Vec::with_capacity(additional_targets.len() + 1);
    targets.push(root_url.clone());
    targets.extend(additional_targets);

    let mut fold_error = None;
    let mut successful_pages = 0_usize;
    {
        let profile_label = progress_writer.profile_label;
        let mut report_progress =
            |progress: collector::CollectionProgress<'_>| progress_writer.write(progress);
        collector.collect_pages(
            &targets,
            cookies,
            &mut report_progress,
            &mut |url, collected| {
                match collected {
                    Ok(page) => {
                        let final_url = page.final_url().unwrap_or_else(|_| url.clone());
                        // Same boundary as the first profile, and it covers this
                        // profile's root page too: a cross-origin redirect is not
                        // a page this run may learn inventory from, so it must
                        // not count towards profile coverage either.
                        if origin_changed(root_url, &final_url) {
                            notes.push(format!(
                                "skipped `{}` on {profile_label}: it left the audited origin for {}",
                                url.path(),
                                final_url.origin().ascii_serialization()
                            ));
                            return Ok(collector::ControlFlow::Continue);
                        }
                        successful_pages += 1;
                        if let Err(error) =
                            fold_collected(table, &final_url, &page, profile_label, notes)
                        {
                            fold_error = Some(error);
                            return Ok(collector::ControlFlow::Stop);
                        }
                    }
                    Err(error) => {
                        notes.push(format!(
                            "skipped `{}` on {profile_label}: {error}",
                            url.path()
                        ));
                    }
                }
                Ok(collector::ControlFlow::Continue)
            },
        )?;
    }
    match fold_error {
        Some(error) => Err(error),
        None => Ok(successful_pages),
    }
}

/// Refuses a crawl where too many pages produced no slots.
fn guard_challenge_rate(table: &evidence::EvidenceTable) -> CliResult<()> {
    let total = table.pages().len();
    let empty = table.empty_pages().len();
    if total == 0 || (empty as f64) <= (total as f64) * MAX_EMPTY_PAGE_SHARE {
        return Ok(());
    }
    let blocked: Vec<&str> = table.empty_pages().iter().map(String::as_str).collect();
    cli_error(format!(
        "{empty} of {total} crawled page(s) produced no ad slots ({}), which usually means \
         bot protection served a challenge instead of the real page. Refusing to write a \
         config from partial evidence; re-run with a valid --cookie for the origin",
        blocked.join(", ")
    ))
}

/// Refuses a merge that would reinterpret templated slots the config already has.
///
/// # Errors
///
/// Returns an error when preserved `{section}` slots were written against a
/// different section policy than this run inferred, since the merge would leave
/// them pointing at ad units nobody configured.
fn validate_merge_policy(
    existing: Option<&CreativeOpportunitiesConfig>,
    inferred: Option<&unit_template::SectionPolicy>,
    replace: bool,
) -> CliResult<()> {
    if replace {
        return Ok(());
    }
    let Some(existing) = existing else {
        return Ok(());
    };
    let preserves_template = existing.slot.iter().any(|slot| {
        slot.gam_unit_path
            .as_deref()
            .is_some_and(|path| path.contains("{section}"))
    });
    let Some(inferred) = inferred.filter(|_| preserves_template) else {
        return Ok(());
    };
    if let Some(configured_segment) = existing.section_segment
        && configured_segment != inferred.section_segment
    {
        return cli_error(format!(
            "refusing to change the section_segment used by preserved templated slots during merge: configured section_segment={configured_segment}; inferred section_segment={}. Re-run with --replace only for an intentional migration",
            inferred.section_segment
        ));
    }
    // A `{section}` slot with no `section_root` cannot load at all —
    // `validate_runtime` requires one — so there is no root value to preserve.
    // Adopting the inferred root makes such a config loadable, provided the
    // independently configured section segment above still agrees.
    let Some(configured_root) = existing
        .section_root
        .as_deref()
        .filter(|root| !root.is_empty())
    else {
        return Ok(());
    };
    let configured_segment = existing.section_segment.unwrap_or(0);
    if configured_root != inferred.section_root || configured_segment != inferred.section_segment {
        return cli_error(format!(
            "refusing to change the section policy used by preserved templated slots during merge: configured section_root={configured_root:?}, section_segment={configured_segment}; inferred section_root={:?}, section_segment={}. Re-run with --replace only for an intentional migration",
            inferred.section_root, inferred.section_segment
        ));
    }
    Ok(())
}

/// Turns the evidence table into slots ready to render.
fn build_render_slots(
    table: &evidence::EvidenceTable,
    inference: Option<&unit_template::InferenceOutcome>,
    policy: Option<&unit_template::SectionPolicy>,
    request: &UpdateSlotsRequest<'_>,
    fallback_section_segment: usize,
    fragmented: &[evidence::FragmentGroup],
    notes: &mut Vec<String>,
) -> CliResult<Vec<slot_toml::RenderSlot>> {
    let skip: std::collections::BTreeSet<&str> = fragmented
        .iter()
        .flat_map(|group| group.div_ids.iter().map(String::as_str))
        .collect();
    // Explicit `--page-pattern` values are an operator override: they apply to
    // every slot and disable inference from observed paths entirely.
    let explicit = !request.page_patterns.is_empty();
    if explicit {
        validate_page_patterns(request.page_patterns)?;
        // Not filtered against `skip`: a borrowed root implies the slot's
        // ad-unit path varied across pages, and `fragmented_slots` only groups
        // slots pinned to exactly one unit path, so the two sets are disjoint.
        if let Some(outcome) = inference
            && !outcome.borrowed_section_root.is_empty()
        {
            let affected = outcome
                .borrowed_section_root
                .iter()
                .map(|stem| format!("`{stem}`"))
                .collect::<Vec<_>>()
                .join(", ");
            return cli_error(format!(
                "cannot apply --page-pattern to slot(s) with div id(s) {affected} because their \
                 {{section}} templates borrow section_root; remove --page-pattern so patterns \
                 can be derived from the paths where each slot was observed"
            ));
        }
    }
    let section_segment = policy.map_or(fallback_section_segment, |policy| policy.section_segment);

    let mut slots = Vec::with_capacity(table.slot_count());
    for slot in table.slots() {
        if skip.contains(slot.div_id.as_str()) {
            continue;
        }
        let patterns = if explicit {
            request.page_patterns.to_vec()
        } else {
            let derived = page_patterns::patterns_for_paths(slot.paths(), section_segment);
            validate_page_patterns(&derived)?;
            derived
        };
        let unit_path = match inference.and_then(|outcome| outcome.decision(&slot.div_id)) {
            Some(unit_template::SlotDecision::Template(template)) => Some(template.clone()),
            Some(unit_template::SlotDecision::Literal(path)) => Some(path.clone()),
            Some(unit_template::SlotDecision::Refuse { reasons }) => {
                notes.push(format!(
                    "skipped refused slot `{}` (`{}`): {}",
                    slot.id,
                    slot.div_id,
                    reasons.join("; ")
                ));
                continue;
            }
            None => None,
        };
        slots.push(slot_toml::RenderSlot::from_evidence(
            &slot.id,
            &slot.div_id,
            unit_path,
            slot.formats.iter().copied(),
            patterns,
            slot.has_prebid,
        ));
    }
    Ok(slots)
}
/// Rejects any page pattern the runtime's glob compiler would not accept.
///
/// Uses [`validate_page_pattern`] so the accepted set is exactly what
/// `CreativeOpportunitySlot::compile_patterns` accepts at startup, including the
/// `**`→`*` normalisation. All patterns are reported at once so an operator
/// passing several `--page-pattern` values fixes them in one pass.
///
/// # Errors
///
/// Returns a user-facing error listing every pattern that does not compile.
fn validate_page_patterns(patterns: &[String]) -> CliResult<()> {
    let invalid: Vec<String> = patterns
        .iter()
        .filter_map(|pattern| validate_page_pattern(pattern).err())
        .collect();
    if invalid.is_empty() {
        return Ok(());
    }
    cli_error(format!(
        "refusing to write invalid page pattern(s): {}",
        invalid.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::io;
    use std::rc::Rc;

    use tempfile::TempDir;

    use super::*;
    use crate::app_config::AppConfigArgs;
    use crate::commands::audit::generate::collector::{
        CollectedPage, CollectedRequest, CollectedScriptTag, PrebidUserIdEvidence,
    };
    use crate::commands::config::init::EXAMPLE_CONFIG;

    struct FakeCollector {
        collected: CollectedPage,
        calls: Cell<usize>,
    }

    struct MutatingCollector {
        collected: CollectedPage,
        config_path: std::path::PathBuf,
        replacement: String,
    }

    impl AuditCollector for MutatingCollector {
        fn collect_page(
            &self,
            _target_url: &Url,
            _cookies: &[(String, String)],
        ) -> CliResult<CollectedPage> {
            fs::write(&self.config_path, &self.replacement)
                .map_err(|error| report_error(format!("failed to mutate test config: {error}")))?;
            Ok(self.collected.clone())
        }
    }

    impl FakeCollector {
        fn new(collected: CollectedPage) -> Self {
            Self {
                collected,
                calls: Cell::new(0),
            }
        }
    }

    impl AuditCollector for FakeCollector {
        fn collect_page(
            &self,
            _target_url: &Url,
            _cookies: &[(String, String)],
        ) -> CliResult<CollectedPage> {
            self.calls.set(self.calls.get() + 1);
            Ok(self.collected.clone())
        }
    }

    /// A collector serving a distinct page per URL, recording the crawl order.
    struct SiteCollector {
        pages: std::collections::HashMap<String, CollectedPage>,
        visited: std::cell::RefCell<Vec<String>>,
    }

    struct FailingCollector;

    #[derive(Clone, Default)]
    struct SharedProgressState {
        bytes: Rc<RefCell<Vec<u8>>>,
        flushes: Rc<Cell<usize>>,
    }

    struct SharedProgressWriter {
        state: SharedProgressState,
    }

    impl Write for SharedProgressWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.state.bytes.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.state.flushes.set(self.state.flushes.get() + 1);
            Ok(())
        }
    }

    struct ObservingProgressCollector {
        collected: CollectedPage,
        state: SharedProgressState,
        saw_flushed_progress: Cell<bool>,
    }

    impl AuditCollector for ObservingProgressCollector {
        fn collect_page(
            &self,
            _target_url: &Url,
            _cookies: &[(String, String)],
        ) -> CliResult<CollectedPage> {
            Ok(self.collected.clone())
        }

        fn collect_site(
            &self,
            root: &Url,
            _cookies: &[(String, String)],
            on_progress: collector::ProgressSink<'_>,
            planner: collector::RootPlanner<'_>,
            on_page: collector::PageSink<'_>,
        ) -> CliResult<()> {
            on_progress(collector::CollectionProgress::Loading {
                current: 1,
                total: None,
                url: root,
            })?;
            self.saw_flushed_progress
                .set(!self.state.bytes.borrow().is_empty() && self.state.flushes.get() > 0);
            on_progress(collector::CollectionProgress::Planning)?;
            let _ = planner(root, &self.collected)?;
            let _ = on_page(root, Ok(self.collected.clone()))?;
            Ok(())
        }
    }

    #[derive(Default)]
    struct ProgressWriter {
        bytes: Vec<u8>,
        flushes: usize,
        fail_write: bool,
        fail_flush: bool,
    }

    impl Write for ProgressWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                return Err(io::Error::other("simulated progress write failure"));
            }
            self.bytes.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if self.fail_flush {
                return Err(io::Error::other("simulated progress flush failure"));
            }
            Ok(())
        }
    }

    #[test]
    fn progress_lines_are_profile_aware_and_flush_immediately() {
        let url =
            Url::parse("https://user:pass@publisher.example/news\u{1b}[31m?token=secret#fragment")
                .expect("should parse progress URL");
        let mut writer = ProgressWriter::default();

        for progress in [
            collector::CollectionProgress::Launching,
            collector::CollectionProgress::Loading {
                current: 1,
                total: None,
                url: &url,
            },
            collector::CollectionProgress::Planning,
            collector::CollectionProgress::Loading {
                current: 2,
                total: Some(17),
                url: &url,
            },
            collector::CollectionProgress::Finalizing,
        ] {
            write_collection_progress(&mut writer, "desktop", progress)
                .expect("should write progress");
        }

        let rendered = String::from_utf8(writer.bytes).expect("should render UTF-8 progress");
        assert_eq!(
            rendered,
            "Auditing desktop: launching browser\n\
             Auditing desktop [1/?]: /news%1B[31m\n\
             Auditing desktop: planning site crawl\n\
             Auditing desktop [2/17]: /news%1B[31m\n\
             Auditing desktop: finalizing browser session\n"
        );
        assert_eq!(writer.flushes, 5, "should flush every progress line");
        assert!(!rendered.contains("user"), "should omit URL userinfo");
        assert!(!rendered.contains("secret"), "should omit URL query values");
        assert!(!rendered.contains("fragment"), "should omit URL fragments");
        assert!(
            !rendered.contains('\u{1b}'),
            "should not emit terminal escapes"
        );
    }

    #[test]
    fn progress_write_and_flush_failures_are_reported() {
        let mut write_failure = ProgressWriter {
            fail_write: true,
            ..ProgressWriter::default()
        };
        let write_error = write_collection_progress(
            &mut write_failure,
            "desktop",
            collector::CollectionProgress::Launching,
        )
        .expect_err("should report progress write failure");
        assert!(format!("{write_error:?}").contains("failed to write audit progress"));

        let mut flush_failure = ProgressWriter {
            fail_flush: true,
            ..ProgressWriter::default()
        };
        let flush_error = write_collection_progress(
            &mut flush_failure,
            "desktop",
            collector::CollectionProgress::Finalizing,
        )
        .expect_err("should report progress flush failure");
        assert!(format!("{flush_error:?}").contains("failed to flush audit progress"));
    }

    #[test]
    fn update_slots_flushes_progress_before_collection_returns() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"123456789\"\n",
        )
        .expect("should write config");
        let state = SharedProgressState::default();
        let collector = ObservingProgressCollector {
            collected: collected_page_with_header_slot(),
            state: state.clone(),
            saw_flushed_progress: Cell::new(false),
        };
        let mut progress_writer = SharedProgressWriter { state };
        let mut out = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut progress_writer,
            &mut io::empty(),
        )
        .expect("should generate slots");

        assert!(
            collector.saw_flushed_progress.get(),
            "collector should observe flushed progress before returning"
        );
        assert!(
            !String::from_utf8(out)
                .expect("should write UTF-8 output")
                .contains("Auditing "),
            "stdout should not contain progress"
        );
    }

    impl AuditCollector for FailingCollector {
        fn collect_page(
            &self,
            target_url: &Url,
            _cookies: &[(String, String)],
        ) -> CliResult<CollectedPage> {
            cli_error(format!("simulated navigation failure for {target_url}"))
        }
    }

    impl SiteCollector {
        fn new(pages: Vec<(&str, CollectedPage)>) -> Self {
            Self {
                pages: pages
                    .into_iter()
                    .map(|(url, page)| (url.to_string(), page))
                    .collect(),
                visited: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl AuditCollector for SiteCollector {
        fn collect_page(
            &self,
            target_url: &Url,
            _cookies: &[(String, String)],
        ) -> CliResult<CollectedPage> {
            self.visited.borrow_mut().push(target_url.to_string());
            self.pages
                .get(target_url.as_str())
                .cloned()
                .ok_or_else(|| report_error(format!("no fake page for {target_url}")))
        }
    }

    /// Builds a page carrying one GPT slot plus same-origin nav links.
    fn site_page(url: &str, unit_path: &str, nav_paths: &[&str]) -> CollectedPage {
        let mut page = collected_page();
        page.requested_url = url.to_string();
        page.final_url = url.to_string();
        page.gpt_slots = vec![collector::CollectedGptSlot {
            gam_unit_path: unit_path.to_string(),
            div_id: "ad-header-0".to_string(),
            sizes: vec![(728, 90)],
        }];
        page.links = nav_paths
            .iter()
            .map(|path| collector::CollectedLink {
                url: format!("https://publisher.example{path}"),
                in_nav: true,
            })
            .collect();
        page
    }

    fn collected_page() -> CollectedPage {
        CollectedPage {
            requested_url: "https://publisher.example/page".to_string(),
            final_url: "https://publisher.example/page".to_string(),
            page_title: Some("Example Publisher".to_string()),
            html: r#"<html><head><title>Example Publisher</title></head></html>"#.to_string(),
            script_tags: vec![
                CollectedScriptTag {
                    src: Some("https://www.googletagmanager.com/gtm.js?id=GTM-ABC123".to_string()),
                    inline_text: None,
                },
                CollectedScriptTag {
                    src: Some("https://securepubads.g.doubleclick.net/tag/js/gpt.js".to_string()),
                    inline_text: None,
                },
            ],
            network_requests: vec![CollectedRequest {
                url: "https://cdn.publisher.example/app.js".to_string(),
                resource_type: Some("script".to_string()),
            }],
            gpt_slots: Vec::new(),
            links: Vec::new(),
            sitemap_locs: Vec::new(),
            prebid_user_ids: PrebidUserIdEvidence::NotCollected,
            warnings: Vec::new(),
        }
    }

    fn collected_lockr_page(metadata: &str, with_script: bool) -> CollectedPage {
        let mut page = collected_page();
        page.html = format!("<html><head>{metadata}</head></html>");
        page.script_tags = if with_script {
            vec![CollectedScriptTag {
                src: None,
                inline_text: Some("window.lockr = {};".to_string()),
            }]
        } else {
            Vec::new()
        };
        page.network_requests.clear();
        page
    }

    /// A collected page carrying one discoverable GPT slot, for `run_update_slots`.
    fn collected_page_with_header_slot() -> CollectedPage {
        let mut collected = collected_page();
        collected.requested_url = "https://publisher.example/".to_string();
        collected.final_url = "https://publisher.example/".to_string();
        collected.gpt_slots = vec![collector::CollectedGptSlot {
            gam_unit_path: "/222/homepage/header".to_string(),
            div_id: "div-gpt-ad-header".to_string(),
            sizes: vec![(728, 90)],
        }];
        collected
    }

    fn collected_page_with_ambiguous_slots(url: &str) -> CollectedPage {
        let mut collected = collected_page();
        collected.requested_url = url.to_string();
        collected.final_url = url.to_string();
        collected.gpt_slots = vec![
            collector::CollectedGptSlot {
                gam_unit_path: "/222/homepage/in-content".to_string(),
                div_id: "ad-x-aaaaaaaaaaaaaaaa-0".to_string(),
                sizes: vec![(300, 250)],
            },
            collector::CollectedGptSlot {
                gam_unit_path: "/222/homepage/in-content".to_string(),
                div_id: "ad-x-bbbbbbbbbbbbbbbb-1".to_string(),
                sizes: vec![(300, 250)],
            },
        ];
        collected
    }

    fn audit_args(url: &str) -> GenerateArgs {
        GenerateArgs {
            url: url.to_string(),
            js_assets: None,
            config: None,
            no_js_assets: false,
            no_config: false,
            force: false,
            cookies: Vec::new(),
            browser: GenerateBrowserOpts::default(),
        }
    }

    #[test]
    fn parse_audit_url_accepts_http_and_https() {
        assert!(parse_audit_url("http://publisher.example").is_ok());
        assert!(parse_audit_url("https://publisher.example").is_ok());
    }

    #[test]
    fn parse_audit_url_rejects_non_http_schemes() {
        for url in [
            "file:///etc/passwd",
            "data:text/html,hello",
            "chrome://version",
        ] {
            let error = parse_audit_url(url).expect_err("should reject non-http URL");
            assert!(
                format!("{error:?}").contains("only supports http/https"),
                "should explain scheme restriction"
            );
        }
    }

    #[test]
    fn repeated_ambiguous_collision_note_is_emitted_once() {
        let mut table = evidence::EvidenceTable::default();
        let mut notes = Vec::new();
        for url in [
            "https://publisher.example/",
            "https://publisher.example/news",
        ] {
            fold_collected(
                &mut table,
                &Url::parse(url).expect("should parse fixture URL"),
                &collected_page_with_ambiguous_slots(url),
                "desktop",
                &mut notes,
            )
            .expect("should fold ambiguous page evidence");
        }

        assert_eq!(
            notes.len(),
            1,
            "the same site-wide collision guidance should not repeat per page"
        );
    }

    #[test]
    fn merge_refuses_to_change_policy_used_by_preserved_templates() {
        let existing: CreativeOpportunitiesConfig = toml::from_str(
            "gam_network_id = \"123\"\nsection_root = \"home\"\nsection_segment = 0\n\
             [[slot]]\nid = \"header\"\ndiv_id = \"ad-header\"\n\
             gam_unit_path = \"/{network_id}/site/{section}\"\npage_patterns = [\"/\"]\n\
             formats = [{ width = 728, height = 90 }]\n",
        )
        .expect("should parse creative config");
        let inferred = unit_template::SectionPolicy {
            section_root: "homepage".to_string(),
            section_segment: 1,
        };

        let error = validate_merge_policy(Some(&existing), Some(&inferred), false)
            .expect_err("merge must preserve the existing template policy");

        assert!(format!("{error:?}").contains("--replace"));
        validate_merge_policy(Some(&existing), Some(&inferred), true)
            .expect("replace is an explicit policy migration");
    }

    #[test]
    fn the_consent_stub_note_is_reported_once_and_unscoped() {
        let mut table = evidence::EvidenceTable::default();
        let mut notes = Vec::new();
        for url in [
            "https://publisher.example/",
            "https://publisher.example/news",
        ] {
            let mut page = collected_page();
            page.requested_url = url.to_string();
            page.final_url = url.to_string();
            page.warnings
                .push(collector::CONSENT_STUB_WARNING.to_string());
            fold_collected(
                &mut table,
                &Url::parse(url).expect("should parse fixture URL"),
                &page,
                "desktop",
                &mut notes,
            )
            .expect("should fold page evidence");
        }

        assert_eq!(
            notes,
            [collector::CONSENT_STUB_WARNING.to_string()],
            "a run-wide fact should appear once, without a page path"
        );
    }

    #[test]
    fn page_warnings_remain_distinct_across_profiles() {
        let mut table = evidence::EvidenceTable::default();
        let mut notes = Vec::new();
        let mut page = collected_page();
        page.requested_url = "https://publisher.example/news".to_string();
        page.final_url = page.requested_url.clone();
        page.warnings.push("navigation did not settle".to_string());
        let url = Url::parse(&page.final_url).expect("should parse fixture URL");

        fold_collected(&mut table, &url, &page, "desktop", &mut notes)
            .expect("should fold desktop evidence");
        fold_collected(&mut table, &url, &page, "mobile", &mut notes)
            .expect("should fold mobile evidence");

        assert_eq!(
            notes.len(),
            2,
            "profile-specific warnings must not collapse"
        );
        assert!(notes.iter().any(|note| note.contains("on desktop")));
        assert!(notes.iter().any(|note| note.contains("on mobile")));
    }

    #[test]
    fn merge_adopts_the_inferred_policy_when_none_is_configured() {
        // A hand-written `{section}` slot with no `section_root` describes a
        // config the runtime refuses to load, so the first merge should repair it
        // rather than demand `--replace` (which would discard the hand-tuned
        // slots it is preserving).
        let existing: CreativeOpportunitiesConfig = toml::from_str(
            "gam_network_id = \"123\"\n\
             [[slot]]\nid = \"header\"\ndiv_id = \"ad-header\"\n\
             gam_unit_path = \"/{network_id}/site/{section}\"\npage_patterns = [\"/\"]\n\
             formats = [{ width = 728, height = 90 }]\n",
        )
        .expect("should parse creative config");
        let inferred = unit_template::SectionPolicy {
            section_root: "homepage".to_string(),
            section_segment: 1,
        };

        validate_merge_policy(Some(&existing), Some(&inferred), false)
            .expect("should have no policy to preserve when section_root is unset");
    }

    #[test]
    fn merge_preserves_an_explicit_segment_when_section_root_is_unset() {
        let existing: CreativeOpportunitiesConfig = toml::from_str(
            "gam_network_id = \"123\"\nsection_segment = 1\n\
             [[slot]]\nid = \"header\"\ndiv_id = \"ad-header\"\n\
             gam_unit_path = \"/{network_id}/site/{section}\"\npage_patterns = [\"/\"]\n\
             formats = [{ width = 728, height = 90 }]\n",
        )
        .expect("should parse creative config");
        let mismatched = unit_template::SectionPolicy {
            section_root: "homepage".to_string(),
            section_segment: 0,
        };

        let error = validate_merge_policy(Some(&existing), Some(&mismatched), false)
            .expect_err("should preserve an explicitly configured segment");

        assert!(format!("{error:?}").contains("section_segment=1"));

        let matching = unit_template::SectionPolicy {
            section_root: "homepage".to_string(),
            section_segment: 1,
        };
        validate_merge_policy(Some(&existing), Some(&matching), false)
            .expect("should adopt a root without changing the configured segment");
    }

    #[test]
    fn resolve_output_plan_rejects_no_outputs() {
        let mut args = audit_args("https://publisher.example");
        args.no_js_assets = true;
        args.no_config = true;

        let error = resolve_output_plan(&args).expect_err("should reject empty output set");

        assert!(
            format!("{error:?}").contains("nothing to do"),
            "should explain no-output error"
        );
    }

    #[test]
    fn resolve_output_plan_rejects_existing_files_without_force() {
        let temp = TempDir::new().expect("should create temp dir");
        let path = temp.path().join("js-assets.toml");
        fs::write(&path, "existing").expect("should write existing file");
        let mut args = audit_args("https://publisher.example");
        args.js_assets = Some(path);
        args.no_config = true;

        let error = resolve_output_plan(&args).expect_err("should reject overwrite");

        assert!(
            format!("{error:?}").contains("refusing to overwrite"),
            "should explain overwrite refusal"
        );
    }

    #[test]
    fn resolve_output_plan_allows_existing_files_with_force() {
        let temp = TempDir::new().expect("should create temp dir");
        let path = temp.path().join("js-assets.toml");
        fs::write(&path, "existing").expect("should write existing file");
        let mut args = audit_args("https://publisher.example");
        args.js_assets = Some(path.clone());
        args.no_config = true;
        args.force = true;

        let plan = resolve_output_plan(&args).expect("should allow forced overwrite");

        assert_eq!(plan.js_assets_path.as_deref(), Some(path.as_path()));
    }

    #[test]
    fn run_generate_writes_selected_outputs_and_summary() {
        let temp = TempDir::new().expect("should create temp dir");
        let js_assets = temp.path().join("audit/js-assets.toml");
        let config = temp.path().join("audit/trusted-server.toml");
        let args = GenerateArgs {
            url: "https://publisher.example/page".to_string(),
            js_assets: Some(js_assets.clone()),
            config: Some(config.clone()),
            no_js_assets: false,
            no_config: false,
            force: false,
            cookies: Vec::new(),
            browser: GenerateBrowserOpts::default(),
        };
        let collector = FakeCollector::new(collected_page());
        let mut out = Vec::new();

        run_generate(&args, &collector, &mut out).expect("should run audit");

        assert_eq!(collector.calls.get(), 1, "should collect page once");
        assert!(js_assets.exists(), "should write JS assets");
        assert!(config.exists(), "should write draft config");
        let summary = String::from_utf8(out).expect("summary should be UTF-8");
        assert!(summary.contains("Audited https://publisher.example/page"));
        assert!(summary.contains("Detected integrations: google_tag_manager, gpt"));
        assert!(summary.contains("Draft config: review before validation and push"));
    }

    #[test]
    fn run_generate_extracts_lockr_app_id_from_page_metadata() {
        for (metadata, expected_id) in [
            (
                r#"<meta name="lockr-signin-app_id" content="  example-app-id  ">"#,
                "example-app-id",
            ),
            (
                r#"<meta name="lockr-signin-app_id" content=""><meta name="lockr-signin-app_id" content="example-app-id">"#,
                "example-app-id",
            ),
            (
                r#"<meta content="example-&quot;app\id&#10;line" name="lockr-signin-app_id">"#,
                "example-\"app\\id\nline",
            ),
        ] {
            for with_script in [false, true] {
                let temp = TempDir::new().expect("should create temp dir");
                let mut args = audit_args("https://publisher.example/page");
                args.js_assets = Some(temp.path().join("js-assets.toml"));
                args.config = Some(temp.path().join("trusted-server.toml"));
                let page = collected_lockr_page(metadata, with_script);

                run_generate(&args, &FakeCollector::new(page), &mut Vec::new())
                    .expect("should generate outputs from offline lockr page");

                let artifact_text =
                    fs::read_to_string(args.js_assets.as_ref().expect("should set audit path"))
                        .expect("should read audit artifact");
                let artifact: toml::Value =
                    toml::from_str(&artifact_text).expect("should parse audit artifact");
                assert_eq!(
                    artifact["lockr_app_id"].as_str(),
                    Some(expected_id),
                    "should persist the normalized public app ID"
                );
                let integrations = artifact["detected_integrations"]
                    .as_array()
                    .expect("should record detected integrations");
                assert_eq!(integrations.len(), 1, "should detect lockr exactly once");
                assert_eq!(
                    integrations[0]["id"].as_str(),
                    Some("lockr"),
                    "should record lockr as the detected integration"
                );
                assert_eq!(
                    integrations[0]["evidence"].as_str(),
                    Some("meta[name=\"lockr-signin-app_id\"]"),
                    "should retain metadata evidence even when a script also detects lockr"
                );
                assert_eq!(
                    artifact["js_asset_count"].as_integer(),
                    Some(0),
                    "should not count inline scripts as JS assets"
                );

                let draft =
                    fs::read_to_string(args.config.as_ref().expect("should set config path"))
                        .expect("should read generated config");
                let config: toml::Value =
                    toml::from_str(&draft).expect("should parse generated config");
                let lockr = &config["integrations"]["lockr"];
                assert_eq!(
                    lockr["app_id"].as_str(),
                    Some(expected_id),
                    "should write the normalized app ID to the draft config"
                );
                assert_eq!(
                    lockr["enabled"].as_bool(),
                    Some(false),
                    "discovering an ID should not enable lockr"
                );
                assert!(
                    draft.contains("# - Detected lockr;"),
                    "should retain manual review"
                );
                let warnings = validate::check_candidate(&draft, &draft)
                    .expect("should validate generated config");
                assert!(
                    warnings.is_empty(),
                    "should pass deploy validation: {warnings:?}"
                );
                let enabled = draft.replacen(
                    "[integrations.lockr]\nenabled = false\n",
                    "[integrations.lockr]\nenabled = true\n",
                    1,
                );
                assert_ne!(enabled, draft, "should find the generated lockr section");
                validate::check_candidate(&enabled, &draft)
                    .expect("should pass deploy validation once lockr is enabled");
                assert!(
                    !draft.contains("# [integrations.lockr]"),
                    "should fill the template's lockr block instead of retaining a second example"
                );
                assert_eq!(
                    draft
                        .lines()
                        .filter(|line| *line == "[integrations.lockr]")
                        .count(),
                    1,
                    "should generate exactly one lockr table"
                );
                let optional_setting = draft.replacen(
                    "# api_endpoint = \"https://identity.example.com\"",
                    "api_endpoint = \"https://identity.example.com\"",
                    1,
                );
                let with_optional: toml::Value = toml::from_str(&optional_setting)
                    .expect("should parse after uncommenting a lockr setting");
                assert_eq!(
                    with_optional["integrations"]["lockr"]["api_endpoint"].as_str(),
                    Some("https://identity.example.com"),
                    "should keep optional settings in the generated lockr section"
                );
                validate::check_candidate(&optional_setting, &draft)
                    .expect("should validate after uncommenting a lockr setting");
            }
        }
    }

    #[test]
    fn run_generate_keeps_lockr_without_app_id_on_manual_review_path() {
        for (metadata, with_script) in [
            ("", true),
            (r#"<meta name="lockr-signin-app_id">"#, true),
            (r#"<meta name="lockr-signin-app_id" content="">"#, true),
            (
                r#"<meta name="lockr-signin-app_id" content=" &#10; ">"#,
                true,
            ),
            (
                r#"<meta name="other-app_id" content="not-a-lockr-id">"#,
                true,
            ),
            (r#"<meta name="lockr-signin-app_id">"#, false),
            (r#"<meta name="lockr-signin-app_id" content="">"#, false),
            (
                r#"<meta name="lockr-signin-app_id" content=" &#10; ">"#,
                false,
            ),
        ] {
            let temp = TempDir::new().expect("should create temp dir");
            let mut args = audit_args("https://publisher.example/page");
            args.js_assets = Some(temp.path().join("js-assets.toml"));
            args.config = Some(temp.path().join("trusted-server.toml"));
            let page = collected_lockr_page(metadata, with_script);

            run_generate(&args, &FakeCollector::new(page), &mut Vec::new())
                .expect("should generate outputs without a lockr app ID");

            let artifact_text =
                fs::read_to_string(args.js_assets.as_ref().expect("should set audit path"))
                    .expect("should read audit artifact");
            let artifact: toml::Value =
                toml::from_str(&artifact_text).expect("should parse audit artifact");
            assert!(
                artifact.get("lockr_app_id").is_none(),
                "should not invent an ID"
            );
            let draft = fs::read_to_string(args.config.as_ref().expect("should set config path"))
                .expect("should read generated config");
            let config: toml::Value =
                toml::from_str(&draft).expect("should parse generated config");
            assert!(
                config["integrations"].get("lockr").is_none(),
                "should not activate a lockr section without an ID"
            );
            assert!(
                draft.contains("# - Detected lockr;"),
                "should retain manual review"
            );
        }
    }

    #[test]
    fn run_generate_writes_detected_prebid_user_id_modules() {
        let temp = TempDir::new().expect("should create temp dir");
        let config = temp.path().join("trusted-server.toml");
        let mut args = audit_args("https://publisher.example/page");
        args.config = Some(config.clone());
        args.no_js_assets = true;
        let mut page = collected_page();
        page.script_tags.push(CollectedScriptTag {
            src: Some("https://cdn.publisher.example/prebid.js".to_string()),
            inline_text: None,
        });
        page.prebid_user_ids = PrebidUserIdEvidence::Read {
            instances: vec![collector::PrebidInstanceUserIds {
                global: "pbjs".to_string(),
                config: collector::PrebidUserIdConfig::Listed {
                    names: vec![
                        "sharedId".to_string(),
                        "pubCommonId".to_string(),
                        "exampleId".to_string(),
                    ],
                    unreported: 0,
                    retain_config: true,
                },
            }],
        };
        let collector = FakeCollector::new(page);
        let mut out = Vec::new();

        run_generate(&args, &collector, &mut out).expect("should run audit");

        let draft = fs::read_to_string(&config).expect("should read draft config");
        let value = toml::from_str::<toml::Value>(&draft).expect("draft should parse as TOML");
        assert_eq!(
            value["integrations"]["prebid"]["bundle"]["modules"]["user_id"],
            toml::Value::Array(vec![toml::Value::String("sharedIdSystem".to_string())]),
            "should write the deduplicated stem for sharedId and its alias"
        );
        assert_eq!(
            value["integrations"]["prebid"]["enabled"].as_bool(),
            Some(false),
            "should not enable Prebid"
        );
        assert!(
            value["integrations"]["prebid"]
                .get("managed_user_ids")
                .is_none(),
            "should not add managed User IDs"
        );
        let warnings =
            validate::check_candidate(&draft, &draft).expect("should validate draft config");
        assert!(
            warnings.is_empty(),
            "should pass deploy validation, got {warnings:?}"
        );
        let summary = String::from_utf8(out).expect("summary should be UTF-8");
        assert!(
            summary.contains("Prebid User ID modules: sharedIdSystem; unmapped: exampleId"),
            "should report stems and unmapped names, got {summary}"
        );
    }

    #[test]
    fn run_generate_keeps_curated_preset_when_prebid_config_is_unreadable() {
        let temp = TempDir::new().expect("should create temp dir");
        let config = temp.path().join("trusted-server.toml");
        let mut args = audit_args("https://publisher.example/page");
        args.config = Some(config.clone());
        args.no_js_assets = true;
        let mut page = collected_page();
        page.script_tags.push(CollectedScriptTag {
            src: Some("https://cdn.publisher.example/prebid.js".to_string()),
            inline_text: None,
        });
        page.prebid_user_ids = PrebidUserIdEvidence::Read {
            instances: Vec::new(),
        };
        let collector = FakeCollector::new(page);
        let mut out = Vec::new();

        run_generate(&args, &collector, &mut out).expect("should run audit");

        let draft = fs::read_to_string(&config).expect("should read draft config");
        let value = toml::from_str::<toml::Value>(&draft).expect("draft should parse as TOML");
        assert!(
            value["integrations"]["prebid"].get("bundle").is_none(),
            "should leave user_id unset so the curated preset applies"
        );
        let summary = String::from_utf8(out).expect("summary should be UTF-8");
        assert!(
            summary.contains("Prebid User ID modules: not written, curated preset kept"),
            "should report the inconclusive read, got {summary}"
        );
    }

    #[test]
    fn run_generate_respects_no_config() {
        let temp = TempDir::new().expect("should create temp dir");
        let js_assets = temp.path().join("js-assets.toml");
        let mut args = audit_args("https://publisher.example/page");
        args.js_assets = Some(js_assets.clone());
        args.no_config = true;
        let collector = FakeCollector::new(collected_lockr_page(
            r#"<meta name="lockr-signin-app_id" content="first-app-id"><meta name="lockr-signin-app_id" content="second-app-id">"#,
            false,
        ));

        run_generate(&args, &collector, &mut Vec::new()).expect("should run audit");

        let artifact = fs::read_to_string(js_assets).expect("should read audit artifact");
        let artifact: toml::Value = toml::from_str(&artifact).expect("should parse audit artifact");
        assert_eq!(
            artifact["lockr_app_id"].as_str(),
            Some("first-app-id"),
            "should keep the first lockr ID even without a draft"
        );
        assert_eq!(
            artifact["warnings"][0].as_str(),
            Some("page carries more than one distinct lockr app ID; the audit keeps the first"),
            "should report the conflict without referring to a draft"
        );
        assert!(
            !temp.path().join("trusted-server.toml").exists(),
            "should not write config"
        );
    }

    #[test]
    fn run_generate_respects_no_js_assets() {
        let temp = TempDir::new().expect("should create temp dir");
        let config = temp.path().join("trusted-server.toml");
        let mut args = audit_args("https://publisher.example/page");
        args.config = Some(config.clone());
        args.no_js_assets = true;
        let collector = FakeCollector::new(collected_page());
        let mut out = Vec::new();

        run_generate(&args, &collector, &mut out).expect("should run audit");

        assert!(config.exists(), "should write config");
        assert!(
            !temp.path().join("js-assets.toml").exists(),
            "should not write JS assets"
        );
        let summary = String::from_utf8(out).expect("summary should be UTF-8");
        assert!(summary.contains("Draft config: review before validation and push"));
    }

    #[test]
    fn run_generate_writes_collector_warnings_to_asset_artifact() {
        let temp = TempDir::new().expect("should create temp dir");
        let js_assets = temp.path().join("js-assets.toml");
        let mut args = audit_args("https://publisher.example/page");
        args.js_assets = Some(js_assets.clone());
        args.no_config = true;
        let mut collected = collected_page();
        collected.warnings.push(
            "browser audit timed out while waiting for the page to settle; results may be partial"
                .to_string(),
        );
        let collector = FakeCollector::new(collected);

        run_generate(&args, &collector, &mut Vec::new()).expect("should run audit");

        let artifact = fs::read_to_string(js_assets).expect("should read artifact");
        assert!(
            artifact.contains("results may be partial"),
            "should persist collector warning"
        );
    }

    #[test]
    fn run_generate_conflict_prevents_collection() {
        let temp = TempDir::new().expect("should create temp dir");
        let js_assets = temp.path().join("js-assets.toml");
        fs::write(&js_assets, "existing").expect("should write existing file");
        let mut args = audit_args("https://publisher.example/page");
        args.js_assets = Some(js_assets);
        args.no_config = true;
        let collector = FakeCollector::new(collected_page());

        let error = run_generate(&args, &collector, &mut Vec::new())
            .expect_err("should reject existing output");

        assert_eq!(collector.calls.get(), 0, "should not collect page");
        assert!(
            format!("{error:?}").contains("refusing to overwrite"),
            "should report overwrite conflict"
        );
    }

    struct FixedPathGenerator {
        paths: std::collections::VecDeque<String>,
    }

    impl FixedPathGenerator {
        fn new(paths: &[&str]) -> Self {
            Self {
                paths: paths.iter().map(|path| (*path).to_string()).collect(),
            }
        }
    }

    impl OpaqueAssetPathGenerator for FixedPathGenerator {
        fn next_path(&mut self) -> String {
            self.paths
                .pop_front()
                .expect("should have a fixed generated asset path")
        }
    }

    fn audited_asset(url: &str, party: AssetParty, integration: Option<&str>) -> AuditedAsset {
        AuditedAsset {
            kind: "script".to_string(),
            url: url.to_string(),
            host: Url::parse(url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
                .unwrap_or_default(),
            party,
            integration: integration.map(str::to_string),
        }
    }

    #[test]
    fn build_draft_config_writes_disabled_js_asset_proxy_candidates() {
        let url = Url::parse("https://publisher.example.com/page").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: Some("Example".to_string()),
            js_asset_count: 2,
            third_party_asset_count: 2,
            detected_integrations: vec![DetectedIntegration {
                id: "gpt".to_string(),
                evidence: "https://gpt.example.com/gpt.js".to_string(),
            }],
            assets: vec![
                audited_asset(
                    "https://cdn.vendor.example.com/sdk.js",
                    AssetParty::ThirdParty,
                    None,
                ),
                audited_asset(
                    "https://gpt.example.com/gpt.js",
                    AssetParty::ThirdParty,
                    Some("gpt"),
                ),
            ],
            warnings: Vec::new(),
        };
        let mut generator = FixedPathGenerator::new(&[
            "/assets/aaaaaaaaaaaaaaaaaaaaaaaa.js",
            "/assets/bbbbbbbbbbbbbbbbbbbbbbbb.js",
        ]);

        let draft = build_draft_config_with_generator(
            &url,
            &artifact,
            &gpt_slots::DiscoveredSlots::default(),
            &mut generator,
        )
        .expect("should build draft config");

        assert_eq!(
            draft.js_asset_proxy_candidate_count, 2,
            "should report generated disabled entries"
        );
        assert!(
            draft
                .toml
                .contains("[integrations.js_asset_proxy]\nenabled = false")
        );
        assert!(draft.toml.contains("/assets/aaaaaaaaaaaaaaaaaaaaaaaa.js"));
        assert!(draft.toml.contains("/assets/bbbbbbbbbbbbbbbbbbbbbbbb.js"));
        assert!(
            draft
                .toml
                .contains("origin_url = \"https://cdn.vendor.example.com/sdk.js\"")
        );
        assert!(draft.toml.contains("proxy = \"disabled\""));
        assert!(draft.toml.contains("Detected integration: gpt"));
        assert!(
            draft
                .toml
                .contains("Native integration may be preferable: [integrations.gpt]")
        );
        assert!(
            !draft.toml.contains("example-vendor-loader"),
            "should remove starter-template placeholder asset"
        );
        assert!(
            draft.toml.contains(
                "# Proxy behavior and first-party asset routing. Kept active with defaults.\n[proxy]"
            ),
            "should preserve documentation for the section following the replaced block"
        );
        let parsed =
            toml::from_str::<toml::Value>(&draft.toml).expect("draft should parse as TOML");
        assert!(
            parsed["integrations"]["js_asset_proxy"]
                .get("cache_ttl_seconds")
                .is_none(),
            "generated config should inherit upstream cache headers by default"
        );
    }

    #[test]
    fn generated_asset_proxy_paths_are_opaque() {
        let url = Url::parse("https://publisher.example.com/page").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 1,
            third_party_asset_count: 1,
            detected_integrations: Vec::new(),
            assets: vec![audited_asset(
                "https://cdn.vendor.example.com/vendor-loader.js",
                AssetParty::ThirdParty,
                None,
            )],
            warnings: Vec::new(),
        };
        let mut generator = FixedPathGenerator::new(&["/assets/0123456789abcdef01234567.js"]);

        let draft = build_draft_config_with_generator(
            &url,
            &artifact,
            &gpt_slots::DiscoveredSlots::default(),
            &mut generator,
        )
        .expect("should build draft config");
        let path_line = draft
            .toml
            .lines()
            .find(|line| line.starts_with("path = ") && line.contains("0123456789abcdef"))
            .expect("should include generated path");

        assert!(path_line.contains("/assets/0123456789abcdef01234567.js"));
        assert!(
            !path_line.contains("vendor")
                && !path_line.contains("cdn")
                && !path_line.contains("loader"),
            "generated path should not include vendor, domain, or filename semantics"
        );
    }

    #[test]
    fn asset_proxy_generation_deduplicates_and_summarizes_skips() {
        let url = Url::parse("https://publisher.example.com/page").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 4,
            third_party_asset_count: 3,
            detected_integrations: Vec::new(),
            assets: vec![
                audited_asset(
                    "https://cdn.vendor.example.com/sdk.js",
                    AssetParty::ThirdParty,
                    None,
                ),
                audited_asset(
                    "https://cdn.vendor.example.com/sdk.js",
                    AssetParty::ThirdParty,
                    None,
                ),
                audited_asset(
                    "https://publisher.example.com/app.js",
                    AssetParty::FirstParty,
                    None,
                ),
                audited_asset(
                    "http://cdn.vendor.example.com/insecure.js",
                    AssetParty::ThirdParty,
                    None,
                ),
            ],
            warnings: Vec::new(),
        };
        let mut generator = FixedPathGenerator::new(&["/assets/111111111111111111111111.js"]);

        let draft = build_draft_config_with_generator(
            &url,
            &artifact,
            &gpt_slots::DiscoveredSlots::default(),
            &mut generator,
        )
        .expect("should build draft config");

        assert_eq!(draft.js_asset_proxy_candidate_count, 1);
        assert_eq!(
            draft
                .toml
                .matches("[[integrations.js_asset_proxy.assets]]")
                .count(),
            1,
            "should only emit one candidate entry"
        );
        assert!(draft.toml.contains("# - 1 first-party script"));
        assert!(draft.toml.contains("# - 1 non-HTTPS third-party script"));
        assert!(draft.toml.contains("# - 1 duplicate script URL"));
    }

    #[test]
    fn asset_proxy_generation_warns_about_query_string_candidates() {
        let url = Url::parse("https://publisher.example.com/page").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 2,
            third_party_asset_count: 2,
            detected_integrations: Vec::new(),
            assets: vec![
                audited_asset(
                    "https://cdn.vendor.example.com/sdk.js?v=one",
                    AssetParty::ThirdParty,
                    None,
                ),
                audited_asset(
                    "https://cdn.vendor.example.com/sdk.js?v=two",
                    AssetParty::ThirdParty,
                    None,
                ),
            ],
            warnings: Vec::new(),
        };
        let mut generator = FixedPathGenerator::new(&[
            "/assets/aaaaaaaaaaaaaaaaaaaaaaaa.js",
            "/assets/bbbbbbbbbbbbbbbbbbbbbbbb.js",
        ]);

        let draft = build_draft_config_with_generator(
            &url,
            &artifact,
            &gpt_slots::DiscoveredSlots::default(),
            &mut generator,
        )
        .expect("should build draft config");

        assert_eq!(draft.js_asset_proxy_candidate_count, 2);
        assert_eq!(
            draft
                .toml
                .matches("This URL includes a query string and must remain stable")
                .count(),
            2,
            "each query-string candidate should explain exact-match behavior"
        );
    }

    #[test]
    fn asset_proxy_generation_with_no_candidates_removes_placeholder_asset() {
        let url = Url::parse("https://publisher.example.com/page").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 1,
            third_party_asset_count: 0,
            detected_integrations: Vec::new(),
            assets: vec![audited_asset(
                "https://publisher.example.com/app.js",
                AssetParty::FirstParty,
                None,
            )],
            warnings: Vec::new(),
        };
        let mut generator = FixedPathGenerator::new(&[]);

        let draft = build_draft_config_with_generator(
            &url,
            &artifact,
            &gpt_slots::DiscoveredSlots::default(),
            &mut generator,
        )
        .expect("should build draft config");

        assert_eq!(draft.js_asset_proxy_candidate_count, 0);
        assert!(
            draft
                .toml
                .contains("No eligible third-party HTTPS script assets")
        );
        assert!(
            !draft
                .toml
                .contains("[[integrations.js_asset_proxy.assets]]"),
            "should not emit asset array entries without candidates"
        );
        assert!(
            !draft.toml.contains("example-vendor-loader"),
            "should remove starter-template placeholder asset"
        );
        toml::from_str::<toml::Value>(&draft.toml).expect("draft should parse as TOML");
    }

    #[test]
    fn run_generate_summary_reports_written_asset_proxy_candidates() {
        let temp = TempDir::new().expect("should create temp dir");
        let config = temp.path().join("trusted-server.toml");
        let mut args = audit_args("https://publisher.example.com/page");
        args.config = Some(config);
        args.no_js_assets = true;
        let collector = FakeCollector::new(collected_page());
        let mut out = Vec::new();

        run_generate(&args, &collector, &mut out).expect("should run audit");

        let summary = String::from_utf8(out).expect("summary should be UTF-8");
        assert!(summary.contains("JS asset proxy candidates:"));
        assert!(summary.contains("disabled entries written to draft config"));
    }

    #[test]
    fn build_draft_config_uses_final_url_and_detected_integrations() {
        let url = Url::parse("https://www.publisher.example:8443/path").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: Some("Example".to_string()),
            js_asset_count: 2,
            third_party_asset_count: 2,
            detected_integrations: vec![
                DetectedIntegration {
                    id: "google_tag_manager".to_string(),
                    evidence: "GTM-ABC123".to_string(),
                },
                DetectedIntegration {
                    id: "gpt".to_string(),
                    evidence: "https://securepubads.g.doubleclick.net/tag/js/gpt.js".to_string(),
                },
                DetectedIntegration {
                    id: "prebid".to_string(),
                    evidence: "inline script matched `prebid`".to_string(),
                },
            ],
            assets: Vec::new(),
            warnings: Vec::new(),
        };

        let draft = build_draft_config(&url, &artifact, &gpt_slots::DiscoveredSlots::default())
            .expect("should build draft config");

        assert!(draft.contains("domain = \"www.publisher.example\""));
        assert!(draft.contains("cookie_domain = \".www.publisher.example\""));
        assert!(draft.contains("origin_url = \"https://www.publisher.example:8443\""));
        assert!(draft.contains("public_origin = \"https://www.publisher.example:8443\""));
        assert!(draft.contains("[integrations.gpt]\nenabled = true"));
        assert!(draft.contains("[integrations.google_tag_manager]\nenabled = true"));
        assert!(draft.contains("container_id = \"GTM-ABC123\""));
        assert!(draft.contains("Detected prebid"));
        toml::from_str::<toml::Value>(&draft).expect("draft should parse as TOML");
    }

    #[test]
    fn build_draft_config_requires_manual_review_for_didomi() {
        let url = Url::parse("https://publisher.example.com").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 0,
            third_party_asset_count: 0,
            detected_integrations: ["didomi", "gpt", "datadome"]
                .into_iter()
                .map(|id| DetectedIntegration {
                    id: id.to_string(),
                    evidence: format!("detected {id} in page"),
                })
                .collect(),
            assets: Vec::new(),
            warnings: Vec::new(),
        };

        let draft = build_draft_config(&url, &artifact, &gpt_slots::DiscoveredSlots::default())
            .expect("should build draft config");
        let config = toml::from_str::<toml::Value>(&draft).expect("should parse draft config");

        assert_eq!(
            config["integrations"]["didomi"]["enabled"].as_bool(),
            Some(false),
            "should keep Didomi disabled until its deployment requirements are reviewed"
        );
        assert!(
            draft.contains("# - Detected didomi; review the corresponding [integrations.didomi] section before enabling it."),
            "should flag detected Didomi for manual review"
        );
        for integration in ["gpt", "datadome"] {
            assert_eq!(
                config["integrations"][integration]["enabled"].as_bool(),
                Some(true),
                "should preserve automatic enablement for {integration}"
            );
        }
    }

    #[test]
    fn build_draft_config_extracts_gtm_container_id_from_url_evidence() {
        let url = Url::parse("https://publisher.example.com").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 0,
            third_party_asset_count: 0,
            detected_integrations: vec![DetectedIntegration {
                id: "google_tag_manager".to_string(),
                evidence: "https://tags.example.com/gtm.js?id=GTM-ABC123&l=dataLayer".to_string(),
            }],
            assets: Vec::new(),
            warnings: Vec::new(),
        };

        let draft = build_draft_config(&url, &artifact, &gpt_slots::DiscoveredSlots::default())
            .expect("should build draft config");
        let config = toml::from_str::<toml::Value>(&draft).expect("should parse draft config");
        let gtm = &config["integrations"]["google_tag_manager"];

        assert_eq!(
            gtm["enabled"].as_bool(),
            Some(true),
            "should enable GTM when URL evidence contains a container ID"
        );
        assert_eq!(
            gtm["container_id"].as_str(),
            Some("GTM-ABC123"),
            "should write only the container ID rather than the evidence URL"
        );
        let warnings =
            validate::check_candidate(&draft, &draft).expect("should validate draft config");
        assert!(
            warnings.is_empty(),
            "should pass deploy validation, got {warnings:?}"
        );
    }

    #[test]
    fn build_draft_config_does_not_enable_gtm_with_invalid_container_id() {
        let url = Url::parse("https://publisher.example.com").expect("should parse URL");
        for evidence in [
            "https://tags.example.com/gtm.js?id=GTM-ABC",
            "https://tags.example.com/gtm.js?id=GTM-ABCDEFGHIJKLMNOPQRSTU",
        ] {
            let artifact = AuditArtifact {
                lockr_app_id: None,
                audited_url: url.to_string(),
                page_title: None,
                js_asset_count: 1,
                third_party_asset_count: 1,
                detected_integrations: vec![DetectedIntegration {
                    id: "google_tag_manager".to_string(),
                    evidence: evidence.to_string(),
                }],
                assets: vec![AuditedAsset {
                    kind: "script".to_string(),
                    url: evidence.to_string(),
                    host: "tags.example.com".to_string(),
                    party: AssetParty::ThirdParty,
                    integration: Some("google_tag_manager".to_string()),
                }],
                warnings: Vec::new(),
            };

            let draft = build_draft_config(&url, &artifact, &gpt_slots::DiscoveredSlots::default())
                .expect("should build draft config");
            let config = toml::from_str::<toml::Value>(&draft).expect("should parse draft config");

            assert_eq!(
                config["integrations"]["google_tag_manager"]["enabled"].as_bool(),
                Some(false),
                "should not enable GTM with an invalid ID in {evidence}"
            );
            assert!(
                draft.contains("# - Detected google_tag_manager;"),
                "should retain manual-review guidance for {evidence}"
            );
            let warnings =
                validate::check_candidate(&draft, &draft).expect("should validate draft config");
            assert!(
                warnings.is_empty(),
                "should pass deploy validation for {evidence}, got {warnings:?}"
            );
        }
    }

    #[test]
    fn build_draft_config_does_not_enable_gtm_without_container_id() {
        let url = Url::parse("https://publisher.example/path").expect("should parse URL");
        let artifact = AuditArtifact {
            lockr_app_id: None,
            audited_url: url.to_string(),
            page_title: None,
            js_asset_count: 1,
            third_party_asset_count: 1,
            detected_integrations: vec![DetectedIntegration {
                id: "google_tag_manager".to_string(),
                evidence: "https://www.googletagmanager.com/gtm.js".to_string(),
            }],
            assets: Vec::new(),
            warnings: Vec::new(),
        };

        let draft = build_draft_config(&url, &artifact, &gpt_slots::DiscoveredSlots::default())
            .expect("should build draft config");

        assert!(draft.contains("[integrations.google_tag_manager]\nenabled = false"));
        assert!(draft.contains("Detected google_tag_manager"));
    }

    #[test]
    fn build_audit_outputs_reconstructs_creative_opportunity_slots() {
        let collected = CollectedPage {
            requested_url: "https://example.com/".to_string(),
            final_url: "https://example.com/".to_string(),
            page_title: Some("Example Publisher".to_string()),
            html: "<html><head></head></html>".to_string(),
            script_tags: Vec::new(),
            network_requests: vec![CollectedRequest {
                url: "https://securepubads.g.doubleclick.net/gampad/ads?\
                      iu_parts=123456789%2Cdesktop%2Chomepage%2Cleaderboard1\
                      &prev_iu_szs=970x250%7C4x1%7C620x366\
                      &dids=div-gpt-ad-leaderboard-1\
                      &prev_scp=baseDivId%3Ddiv-gpt-ad-leaderboard-1%26test%3Dprebid"
                    .to_string(),
                resource_type: Some("fetch".to_string()),
            }],
            gpt_slots: Vec::new(),
            links: Vec::new(),
            sitemap_locs: Vec::new(),
            prebid_user_ids: PrebidUserIdEvidence::NotCollected,
            warnings: Vec::new(),
        };

        let outputs = build_audit_outputs(&collected).expect("should build outputs");
        assert_eq!(outputs.ad_slot_count, 1, "should discover one slot");

        // The drafted config must be valid TOML with the reconstructed slot.
        let value = toml::from_str::<toml::Value>(&outputs.draft_config_toml)
            .expect("should parse draft config");
        let creative = &value["creative_opportunities"];
        assert_eq!(creative["gam_network_id"].as_str(), Some("123456789"));
        let slot = &creative["slot"][0];
        assert_eq!(slot["id"].as_str(), Some("leaderboard-1"));
        assert_eq!(
            slot["gam_unit_path"].as_str(),
            Some("/123456789/desktop/homepage/leaderboard1")
        );
        assert_eq!(
            slot["formats"][0]["width"].as_integer(),
            Some(970),
            "should keep the 970x250 pixel size"
        );
        assert!(
            slot["providers"]["prebid"].is_table(),
            "prev_scp test=prebid should emit a prebid provider"
        );
    }

    #[test]
    fn render_discovered_slots_escapes_page_controlled_strings() {
        // Slot fields scraped from the live page must be escaped so a quote
        // cannot inject TOML into the drafted config.
        let registry = vec![collector::CollectedGptSlot {
            gam_unit_path: "/222/homepage/head\"er".to_string(),
            div_id: "div-gpt-ad-head\"er".to_string(),
            sizes: vec![(728, 90)],
        }];
        let slots = gpt_slots::discover_gpt_slots(&registry, &[], false);
        let url = Url::parse("https://publisher.example/").expect("should parse URL");

        let rendered = render_discovered_slots(&url, &slots);

        let value = toml::from_str::<toml::Value>(&rendered)
            .expect("should render valid TOML despite embedded quotes");
        let slot = &value["creative_opportunities"]["slot"][0];
        assert_eq!(
            slot["div_id"].as_str(),
            Some("div-gpt-ad-head\"er"),
            "should keep the quote as data, not TOML syntax"
        );
    }

    #[test]
    fn update_slots_defaults_pattern_to_final_url_after_redirect() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"111\"\n",
        )
        .expect("should write config");
        // The requested URL redirects; slots are scraped from the final page.
        let mut collected = collected_page();
        collected.requested_url = "https://publisher.example/".to_string();
        collected.final_url = "https://publisher.example/news/story".to_string();
        collected.gpt_slots = vec![collector::CollectedGptSlot {
            gam_unit_path: "/222/homepage/header".to_string(),
            div_id: "div-gpt-ad-header".to_string(),
            sizes: vec![(728, 90)],
        }];
        let collector = FakeCollector::new(collected);
        let mut out = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect("should update slots");

        let written = fs::read_to_string(&config_path).expect("should read config");
        let value = toml::from_str::<toml::Value>(&written).expect("should parse valid TOML");
        let patterns: Vec<&str> = value["creative_opportunities"]["slot"][0]["page_patterns"]
            .as_array()
            .expect("should have page_patterns array")
            .iter()
            .map(|entry| entry.as_str().expect("should have pattern string"))
            .collect();
        // Patterns come from the post-redirect path: had the requested `/` been
        // used, this would be `["/"]`. They now cover the whole section rather
        // than only the one article that happened to be scraped.
        assert_eq!(
            patterns,
            ["/news", "/news/*"],
            "should derive section patterns from the post-redirect path"
        );
    }

    #[test]
    fn update_slots_reports_preserved_unobserved_slots_contextually() {
        for (scroll, expected_follow_up, unexpected_follow_up) in [
            (false, "or --scroll", "page/profile coverage"),
            (true, "page/profile coverage", "or --scroll"),
        ] {
            let temp = TempDir::new().expect("should create temp dir");
            let config_path = temp.path().join("trusted-server.toml");
            let mut original = loadable_config()
                .replace("gam_network_id = \"123456789\"", "gam_network_id = \"222\"");
            original.push_str(
                "\n[[creative_opportunities.slot]]\n\
                 id = \"header\"\n\
                 div_id = \"div-gpt-ad-header\"\n\
                 gam_unit_path = \"/222/homepage/header\"\n\
                 page_patterns = [\"/\"]\n\
                 formats = [{ width = 728, height = 90 }]\n\n\
                 [[creative_opportunities.slot]]\n\
                 id = \"sidebar\"\n\
                 div_id = \"ad-sidebar\"\n\
                 gam_unit_path = \"/222/sidebar\"\n\
                 page_patterns = [\"/news/*\"]\n\
                 formats = [{ width = 300, height = 250 }]\n",
            );
            fs::write(&config_path, &original).expect("should write config");
            let existing = crate::commands::audit::creative_config(&original, &config_path)
                .expect("should parse config")
                .expect("should have creative opportunities");
            let collector = FakeCollector::new(collected_page_with_header_slot());
            let mut out = Vec::new();
            let mut notes = Vec::new();

            run_update_slots(
                &UpdateSlotsRequest {
                    url: "https://publisher.example/",
                    config_path: &config_path,
                    existing_creative: Some(&existing),
                    page_patterns: &[],
                    replace: false,
                    cookies: &[],
                    dry_run: true,
                    yes: false,
                    interactive: false,
                    scroll,
                    budget: CrawlBudget::default(),
                },
                &[("desktop", &collector)],
                &mut out,
                &mut notes,
                &mut io::empty(),
            )
            .expect("should preserve unobserved slot");

            let notes = String::from_utf8(notes).expect("notes should be UTF-8");
            assert!(
                notes.contains(
                    "preserved 1 configured slot(s) not observed during this crawl: sidebar"
                ),
                "should name the preserved slot, got {notes:?}"
            );
            assert!(
                notes.contains(expected_follow_up),
                "should suggest the follow-up matching the scroll setting, got {notes:?}"
            );
            assert!(
                !notes.contains(unexpected_follow_up),
                "should omit the follow-up that does not apply, got {notes:?}"
            );
            assert!(
                notes.contains("discards every hand-written field"),
                "should explain the full cost of --replace, got {notes:?}"
            );
            assert!(out.is_empty(), "unchanged dry-run stdout should stay empty");
            assert_eq!(
                fs::read_to_string(&config_path).expect("should read config"),
                original,
                "dry-run should preserve the original config"
            );
        }
    }

    #[test]
    fn observed_but_refused_slot_is_not_reported_as_unobserved() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let mut original = loadable_config();
        original.push_str(
            "\n[[creative_opportunities.slot]]\n\
             id = \"stable\"\n\
             div_id = \"ad-stable\"\n\
             gam_unit_path = \"/123456789/site/header\"\n\
             page_patterns = [\"/\"]\n\
             formats = [{ width = 728, height = 90 }]\n\n\
             [[creative_opportunities.slot]]\n\
             id = \"ad-refused\"\n\
             gam_unit_path = \"/123456789/desktop/homepage\"\n\
             page_patterns = [\"/\"]\n\
             formats = [{ width = 300, height = 250 }]\n",
        );
        fs::write(&config_path, &original).expect("should write config");
        let existing = crate::commands::audit::creative_config(&original, &config_path)
            .expect("should parse config")
            .expect("should have creative opportunities");

        let page = |profile: &str| {
            let mut page = collected_page();
            page.requested_url = "https://publisher.example/".to_string();
            page.final_url = page.requested_url.clone();
            page.gpt_slots = vec![
                collector::CollectedGptSlot {
                    gam_unit_path: "/123456789/site/header".to_string(),
                    div_id: "ad-stable".to_string(),
                    sizes: vec![(728, 90)],
                },
                collector::CollectedGptSlot {
                    gam_unit_path: format!("/123456789/{profile}/homepage"),
                    div_id: "ad-refused".to_string(),
                    sizes: vec![(300, 250)],
                },
            ];
            page
        };
        let desktop = FakeCollector::new(page("desktop"));
        let mobile = FakeCollector::new(page("mobile"));
        let mut out = Vec::new();
        let mut notes = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: Some(&existing),
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: true,
                yes: false,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &desktop), ("mobile", &mobile)],
            &mut out,
            &mut notes,
            &mut io::empty(),
        )
        .expect("the accepted slot should let generation complete");

        let notes = String::from_utf8(notes).expect("notes should be UTF-8");
        assert!(
            notes.contains("skipped refused slot `ad-refused` (`ad-refused`)"),
            "should retain the refusal diagnostic, got {notes:?}"
        );
        assert!(
            !notes.contains("not observed during this crawl: ad-refused"),
            "a crawl-observed refused slot must not be labeled unobserved, got {notes:?}"
        );
    }

    #[test]
    fn ambiguous_configured_stem_is_not_reported_as_unobserved() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let mut original =
            loadable_config().replace("gam_network_id = \"123456789\"", "gam_network_id = \"222\"");
        original.push_str(
            "\n[[creative_opportunities.slot]]\n\
             id = \"in-content\"\n\
             div_id = \"ad-x\"\n\
             gam_unit_path = \"/222/homepage/in-content\"\n\
             page_patterns = [\"/\"]\n\
             formats = [{ width = 300, height = 250 }]\n",
        );
        fs::write(&config_path, &original).expect("should write config");
        let existing = crate::commands::audit::creative_config(&original, &config_path)
            .expect("should parse config")
            .expect("should have creative opportunities");
        let mut page = collected_page_with_ambiguous_slots("https://publisher.example/");
        page.gpt_slots.push(collector::CollectedGptSlot {
            gam_unit_path: "/222/site/header".to_string(),
            div_id: "ad-stable".to_string(),
            sizes: vec![(728, 90)],
        });
        let collector = FakeCollector::new(page);
        let mut notes = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: Some(&existing),
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: true,
                yes: false,
                interactive: false,
                scroll: true,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut notes,
            &mut io::empty(),
        )
        .expect("should preserve the configured ambiguous placement");

        let notes = String::from_utf8(notes).expect("notes should be UTF-8");
        assert!(
            notes.contains("skipped ambiguous div-id prefix `ad-x`"),
            "should retain the ambiguity diagnostic, got {notes:?}"
        );
        assert!(
            !notes.contains("not observed during this crawl: in-content"),
            "an ambiguity-refused placement must not be labeled unobserved, got {notes:?}"
        );
    }

    #[test]
    fn volatile_refusals_from_registry_and_requests_keep_prefix_observed() {
        for source in ["registry", "request"] {
            let temp = TempDir::new().expect("should create temp dir");
            let config_path = temp.path().join("trusted-server.toml");
            let mut original = loadable_config();
            original.push_str(
                "\n[[creative_opportunities.slot]]\n\
                 id = \"stable\"\n\
                 div_id = \"ad-stable\"\n\
                 gam_unit_path = \"/123456789/site/header\"\n\
                 page_patterns = [\"/\"]\n\
                 formats = [{ width = 728, height = 90 }]\n\n\
                 [[creative_opportunities.slot]]\n\
                 id = \"volatile-family\"\n\
                 div_id = \"vendor-tag\"\n\
                 gam_unit_path = \"/123456789/site/overlay\"\n\
                 page_patterns = [\"/\"]\n\
                 formats = [{ width = 300, height = 250 }]\n",
            );
            fs::write(&config_path, &original).expect("should write config");
            let existing = crate::commands::audit::creative_config(&original, &config_path)
                .expect("should parse config")
                .expect("should have creative opportunities");
            let mut page = collected_page();
            page.requested_url = "https://publisher.example/".to_string();
            page.final_url = page.requested_url.clone();
            page.gpt_slots.push(collector::CollectedGptSlot {
                gam_unit_path: "/123456789/site/header".to_string(),
                div_id: "ad-stable".to_string(),
                sizes: vec![(728, 90)],
            });
            let volatile_div = "vendor-tag_1724112345678AbCdEfGh_slot_overlay_1";
            if source == "registry" {
                page.gpt_slots.push(collector::CollectedGptSlot {
                    gam_unit_path: "/123456789/site/overlay".to_string(),
                    div_id: volatile_div.to_string(),
                    sizes: vec![(300, 250)],
                });
            } else {
                page.network_requests.push(CollectedRequest {
                    url: format!(
                        "https://securepubads.g.doubleclick.net/gampad/ads?\
                         iu_parts=123456789%2Csite%2Coverlay&dids={volatile_div}\
                         &prev_iu_szs=300x250"
                    ),
                    resource_type: Some("fetch".to_string()),
                });
            }
            let collector = FakeCollector::new(page);
            let mut notes = Vec::new();

            run_update_slots(
                &UpdateSlotsRequest {
                    url: "https://publisher.example/",
                    config_path: &config_path,
                    existing_creative: Some(&existing),
                    page_patterns: &[],
                    replace: false,
                    cookies: &[],
                    dry_run: true,
                    yes: false,
                    interactive: false,
                    scroll: true,
                    budget: CrawlBudget::default(),
                },
                &[("desktop", &collector)],
                &mut std::io::sink(),
                &mut notes,
                &mut io::empty(),
            )
            .expect("the stable slot should let generation complete");

            let notes = String::from_utf8(notes).expect("notes should be UTF-8");
            assert!(
                notes.contains("skipped volatile div-id family `vendor-tag`"),
                "should retain the {source} volatile refusal, got {notes:?}"
            );
            assert!(
                !notes.contains("not observed during this crawl: volatile-family"),
                "a live configured prefix refused from {source} evidence must stay observed, got {notes:?}"
            );
        }
    }

    #[test]
    fn static_locale_root_slot_uses_the_planned_section_depth_for_patterns() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"123456789\"\n",
        )
        .expect("should write config");
        let nav = ["/en/news"];
        let mut root_page = site_page("https://publisher.example/en", "/123456789/site/root", &nav);
        root_page.gpt_slots[0].div_id = "ad-root-only".to_string();
        let collector = SiteCollector::new(vec![
            ("https://publisher.example/en", root_page),
            (
                "https://publisher.example/en/news",
                site_page(
                    "https://publisher.example/en/news",
                    "/123456789/site/static",
                    &nav,
                ),
            ),
        ]);

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/en",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect("should write static locale-root slot");

        let written = fs::read_to_string(&config_path).expect("should read config");
        let value = toml::from_str::<toml::Value>(&written).expect("should parse config");
        let slots = value["creative_opportunities"]["slot"]
            .as_array()
            .expect("should have slots");
        let target = slots
            .iter()
            .find(|slot| slot["div_id"].as_str() == Some("ad-header-0"))
            .expect("should have the section slot");
        let patterns = target["page_patterns"]
            .as_array()
            .expect("should have patterns")
            .iter()
            .map(|pattern| pattern.as_str().expect("should be string"))
            .collect::<Vec<_>>();
        assert_eq!(patterns, ["/en/news", "/en/news/*"]);
    }

    #[test]
    fn update_slots_rejects_a_cross_origin_root_redirect() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = "[creative_opportunities]\ngam_network_id = \"111\"\n";
        fs::write(&config_path, original).expect("should write config");
        let mut collected = collected_page_with_header_slot();
        collected.final_url = "https://foreign.example/news".to_string();
        let collector = FakeCollector::new(collected);

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[("session".to_string(), "secret".to_string())],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("cross-origin redirect must leave the requested trust boundary");

        assert!(format!("{error:?}").contains("cross-origin"));
        assert_eq!(
            fs::read_to_string(&config_path).expect("should read config"),
            original,
            "foreign evidence must not rewrite the config"
        );
    }

    #[test]
    fn update_slots_skips_a_section_page_that_redirects_off_origin() {
        // Only the root navigation was origin-checked before planning. A section
        // page that redirects away must not contribute its slots, unit paths or
        // page patterns to the generated config either.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"123456789\"\n",
        )
        .expect("should write config");
        let nav = ["/news"];
        let mut root_page = site_page(
            "https://publisher.example/",
            "/123456789/site/homepage",
            &nav,
        );
        root_page.gpt_slots[0].div_id = "ad-root".to_string();
        let mut redirected = site_page(
            "https://publisher.example/news",
            "/999888777/foreign/news",
            &nav,
        );
        redirected.final_url = "https://foreign.example/news".to_string();
        redirected.gpt_slots[0].div_id = "ad-foreign".to_string();
        let collector = SiteCollector::new(vec![
            ("https://publisher.example/", root_page),
            ("https://publisher.example/news", redirected),
        ]);
        let mut err = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                budget: CrawlBudget::default(),
                scroll: false,
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut err,
            &mut io::empty(),
        )
        .expect("should generate from the same-origin evidence alone");

        let written = fs::read_to_string(&config_path).expect("should read config");
        assert!(
            written.contains("ad-root"),
            "same-origin evidence should still be written, got:\n{written}"
        );
        assert!(
            !written.contains("ad-foreign") && !written.contains("999888777"),
            "the redirect destination must not reach the config, got:\n{written}"
        );
        let progress = String::from_utf8_lossy(&err);
        assert!(
            progress.contains(
                "skipped `/news` on desktop: it left the audited origin for https://foreign.example"
            ),
            "the skipped section page should be reported, got:\n{progress}"
        );
    }

    #[test]
    fn update_slots_skips_a_later_profile_root_that_redirects_off_origin() {
        // The later profiles re-walk the plan without a fresh root origin check.
        // A mobile root that redirects away carries a foreign ad unit for the
        // same div the desktop profile saw; folding it would both write foreign
        // inventory and fake a device disagreement on the real slot.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"123456789\"\n",
        )
        .expect("should write config");
        let nav = ["/news"];
        let section_page = |unit_path: &str| {
            let mut page = site_page("https://publisher.example/news", unit_path, &nav);
            page.gpt_slots[0].div_id = "ad-news".to_string();
            page
        };
        let mut desktop_root = site_page(
            "https://publisher.example/",
            "/123456789/site/homepage",
            &nav,
        );
        desktop_root.gpt_slots[0].div_id = "ad-root".to_string();
        let mut mobile_root = site_page(
            "https://publisher.example/",
            "/999888777/foreign/homepage",
            &nav,
        );
        mobile_root.gpt_slots[0].div_id = "ad-root".to_string();
        mobile_root.final_url = "https://foreign.example/".to_string();
        let desktop = SiteCollector::new(vec![
            ("https://publisher.example/", desktop_root),
            (
                "https://publisher.example/news",
                section_page("/123456789/site/news"),
            ),
        ]);
        let mobile = SiteCollector::new(vec![
            ("https://publisher.example/", mobile_root),
            (
                "https://publisher.example/news",
                section_page("/123456789/site/news"),
            ),
        ]);
        let mut err = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                budget: CrawlBudget::default(),
                scroll: false,
            },
            &[("desktop", &desktop), ("mobile", &mobile)],
            &mut std::io::sink(),
            &mut err,
            &mut io::empty(),
        )
        .expect("the same-origin pages of both profiles agree");

        let written = fs::read_to_string(&config_path).expect("should read config");
        assert!(
            written.contains("/123456789/site/homepage"),
            "the same-origin root unit path should be written, got:\n{written}"
        );
        assert!(
            !written.contains("999888777"),
            "the redirect destination must not reach the config, got:\n{written}"
        );
        let progress = String::from_utf8_lossy(&err);
        assert!(
            progress.contains(
                "skipped `/` on mobile: it left the audited origin for https://foreign.example"
            ),
            "the skipped profile root should be reported, got:\n{progress}"
        );
    }

    #[test]
    fn update_slots_accepts_a_same_host_https_upgrade() {
        // The ordinary canonical redirect: an operator types the bare http URL
        // and the site upgrades it. The host is unchanged, so the cookie and
        // audit trust boundary is unchanged, and generation must not stall on it.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"111\"\n",
        )
        .expect("should write config");
        let mut collected = collected_page_with_header_slot();
        collected.requested_url = "http://publisher.example/".to_string();
        collected.final_url = "https://publisher.example/".to_string();
        let collector = FakeCollector::new(collected);
        let mut notes = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "http://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[("session".to_string(), "secret".to_string())],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut notes,
            &mut io::empty(),
        )
        .expect("a same-host HTTPS upgrade should not be treated as cross-origin");

        let written = fs::read_to_string(&config_path).expect("should read config");
        let value = toml::from_str::<toml::Value>(&written).expect("should parse config");
        assert_eq!(
            value["creative_opportunities"]["slot"][0]["div_id"].as_str(),
            Some("div-gpt-ad-header"),
            "evidence from the upgraded root should be written"
        );
        let notes = String::from_utf8(notes).expect("notes should be UTF-8");
        assert!(
            notes.contains(
                "followed a root redirect from `http://publisher.example/` to \
                 `https://publisher.example/`"
            ),
            "an accepted redirect should say the run switched URLs, got {notes:?}"
        );
    }

    #[test]
    fn update_slots_rejects_an_https_downgrade_root_redirect() {
        // The mirror image of the accepted upgrade: same host, but dropping TLS
        // leaves the requested trust boundary and must still be refused.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = "[creative_opportunities]\ngam_network_id = \"111\"\n";
        fs::write(&config_path, original).expect("should write config");
        let mut collected = collected_page_with_header_slot();
        collected.final_url = "http://publisher.example/".to_string();
        let collector = FakeCollector::new(collected);

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[("session".to_string(), "secret".to_string())],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("an HTTPS downgrade must leave the requested trust boundary");

        assert!(format!("{error:?}").contains("cross-origin"));
        assert_eq!(
            fs::read_to_string(&config_path).expect("should read config"),
            original,
            "downgraded evidence must not rewrite the config"
        );
    }

    #[test]
    fn update_slots_requires_evidence_from_every_selected_profile() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");
        let desktop = FakeCollector::new(collected_page_with_header_slot());

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &desktop), ("mobile", &FailingCollector)],
            &mut std::io::sink(),
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("a selected profile with no usable page must refuse generation");

        assert!(format!("{error:?}").contains("mobile"));
        assert_eq!(
            fs::read_to_string(&config_path).expect("should read config"),
            original,
            "incomplete profile coverage must not rewrite the config"
        );
    }

    #[test]
    fn update_slots_omits_lockr_app_id_conflicts_from_notes() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"123456789\"\n",
        )
        .expect("should write config");
        let mut page = collected_page_with_header_slot();
        page.html = r#"<html><head><meta name="lockr-signin-app_id" content="first-app-id"><meta name="lockr-signin-app_id" content="second-app-id"></head></html>"#.to_string();
        let collector = FakeCollector::new(page);
        let mut err = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: true,
                yes: false,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut Vec::new(),
            &mut err,
            &mut io::empty(),
        )
        .expect("should preview generated slots");

        let notes = String::from_utf8(err).expect("should write UTF-8 notes");
        assert!(
            !notes.contains("lockr app ID"),
            "should not report a generate-only lockr conflict during slot generation: {notes}"
        );
    }

    #[test]
    fn update_slots_rejects_invalid_page_pattern_without_touching_config() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = "[creative_opportunities]\ngam_network_id = \"111\"\n";
        fs::write(&config_path, original).expect("should write config");
        let collector = FakeCollector::new(collected_page_with_header_slot());
        let mut out = Vec::new();

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &["[".to_string()],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("should reject an invalid glob");

        assert!(
            format!("{error:?}").contains("page pattern '['"),
            "error should name the offending pattern, got {error:?}"
        );
        assert_eq!(
            fs::read_to_string(&config_path).expect("should read config"),
            original,
            "a rejected pattern must leave the operator config untouched"
        );
    }

    #[test]
    fn explicit_page_patterns_refuse_a_template_that_borrows_section_root() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");

        let nav = ["/news", "/deals"];
        let root = site_page(
            "https://publisher.example/",
            "/123456789/site/homepage",
            &nav,
        );
        let mut news = site_page(
            "https://publisher.example/news",
            "/123456789/site/news",
            &nav,
        );
        news.gpt_slots.push(collector::CollectedGptSlot {
            gam_unit_path: "/123456789/site/news".to_string(),
            div_id: "ad-sidebar".to_string(),
            sizes: vec![(300, 250)],
        });
        let mut deals = site_page(
            "https://publisher.example/deals",
            "/123456789/site/deals",
            &nav,
        );
        deals.gpt_slots.push(collector::CollectedGptSlot {
            gam_unit_path: "/123456789/site/deals".to_string(),
            div_id: "ad-sidebar".to_string(),
            sizes: vec![(300, 250)],
        });
        let collector = SiteCollector::new(vec![
            ("https://publisher.example/", root),
            ("https://publisher.example/news", news),
            ("https://publisher.example/deals", deals),
        ]);

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &["/".to_string(), "/*".to_string()],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("explicit patterns cannot preserve borrowed-root safety");

        let message = format!("{error:?}");
        assert!(message.contains("--page-pattern"), "got {message}");
        assert!(message.contains("ad-sidebar"), "got {message}");
        assert_eq!(
            fs::read_to_string(&config_path).expect("should read config"),
            original,
            "a refused override must leave the config unchanged"
        );
    }

    #[test]
    fn update_slots_accepts_double_star_pattern_like_the_runtime() {
        // `/20**` does not compile directly but the runtime normalises it to
        // `/20*`; validation must accept exactly what the runtime accepts.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"111\"\n",
        )
        .expect("should write config");
        let collector = FakeCollector::new(collected_page_with_header_slot());
        let mut out = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &["/20**".to_string()],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect("should accept a runtime-normalisable pattern");

        let written = fs::read_to_string(&config_path).expect("should read config");
        let value = toml::from_str::<toml::Value>(&written).expect("valid TOML");
        assert_eq!(
            value["creative_opportunities"]["slot"][0]["page_patterns"][0].as_str(),
            Some("/20**")
        );
    }

    #[test]
    fn update_slots_write_replaces_the_config_without_leaving_temp_files() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(
            &config_path,
            "[creative_opportunities]\ngam_network_id = \"111\"\n",
        )
        .expect("should write config");
        let collector = FakeCollector::new(collected_page_with_header_slot());
        let mut out = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect("should update slots");

        let entries: Vec<String> = fs::read_dir(temp.path())
            .expect("should read temp dir")
            .map(|entry| {
                entry
                    .expect("should read entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            entries,
            ["trusted-server.toml"],
            "the atomic write should leave no stray temp file behind"
        );
        let written = fs::read_to_string(&config_path).expect("should read config");
        toml::from_str::<toml::Value>(&written).expect("rewritten config is valid TOML");
    }

    /// A config with fictional resolved secrets and non-placeholder publisher
    /// values, so both source validation and runtime loading can be exercised.
    fn loadable_config() -> String {
        EXAMPLE_CONFIG
            .replace(
                "password = \"handler_password\"",
                "password = \"test-admin-password-32-bytes-minimum\"",
            )
            .replace(
                "passphrase = \"ec_passphrase\"",
                "passphrase = \"test-ec-passphrase-32-bytes-minimum\"",
            )
            .replace(
                "proxy_secret = \"publisher_proxy_secret\"",
                "proxy_secret = \"test-proxy-secret-32-bytes-minimum\"",
            )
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

    /// A three-page site whose header ad unit tracks the section, so the crawl
    /// infers a `{section}` template.
    fn templated_site_collector() -> SiteCollector {
        let nav = ["/news", "/deals"];
        SiteCollector::new(vec![
            (
                "https://publisher.example/",
                site_page(
                    "https://publisher.example/",
                    "/123456789/site/homepage",
                    &nav,
                ),
            ),
            (
                "https://publisher.example/news",
                site_page(
                    "https://publisher.example/news",
                    "/123456789/site/news",
                    &nav,
                ),
            ),
            (
                "https://publisher.example/deals",
                site_page(
                    "https://publisher.example/deals",
                    "/123456789/site/deals",
                    &nav,
                ),
            ),
        ])
    }

    #[test]
    fn a_crawl_writes_a_section_template_and_per_section_patterns() {
        // The end-to-end payoff: crawl sections, reconcile the slot across them,
        // infer `{section}`, and write a config the runtime loads.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");

        let collector = templated_site_collector();
        let mut out = Vec::new();
        let mut err = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut err,
            &mut io::empty(),
        )
        .expect("should crawl and update slots");

        let written = fs::read_to_string(&config_path).expect("should read config");
        let value = toml::from_str::<toml::Value>(&written).expect("valid TOML");
        let creative = &value["creative_opportunities"];

        assert_eq!(
            creative["section_root"].as_str(),
            Some("homepage"),
            "the unvisited-section fallback should come from the root page"
        );
        assert_eq!(creative["section_segment"].as_integer(), Some(0));
        let slot = &creative["slot"][0];
        assert_eq!(
            slot["gam_unit_path"].as_str(),
            Some("/{network_id}/site/{section}"),
            "the varying segment should become a template"
        );
        let patterns: Vec<&str> = slot["page_patterns"]
            .as_array()
            .expect("patterns array")
            .iter()
            .map(|entry| entry.as_str().expect("pattern"))
            .collect();
        assert_eq!(
            patterns,
            ["/", "/deals", "/deals/*", "/news", "/news/*"],
            "each witnessed section should contribute both halves of its pair"
        );

        // The whole point of the gate: what was written must actually load.
        trusted_server_core::settings::Settings::from_toml(&written)
            .expect("generated config must load through the runtime path");

        let report = String::from_utf8(err).expect("should produce UTF-8 output");
        assert!(
            report.contains("Deploy a template-aware binary BEFORE pushing"),
            "a templated config must warn about the rollback contract, got:\n{report}"
        );
    }

    #[test]
    fn disagreeing_device_profiles_refuse_to_write_a_unit_path() {
        // Two profiles serving different ad units for the same page is exactly
        // the failure a single-profile crawl cannot see. Writing either path
        // would be correct for one device and silently wrong for the other.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");

        let nav = ["/news"];
        let desktop = SiteCollector::new(vec![
            (
                "https://publisher.example/",
                site_page(
                    "https://publisher.example/",
                    "/123456789/desktop/homepage",
                    &nav,
                ),
            ),
            (
                "https://publisher.example/news",
                site_page(
                    "https://publisher.example/news",
                    "/123456789/desktop/news",
                    &nav,
                ),
            ),
        ]);
        let mobile = SiteCollector::new(vec![
            (
                "https://publisher.example/",
                site_page(
                    "https://publisher.example/",
                    "/123456789/mobile/homepage",
                    &nav,
                ),
            ),
            (
                "https://publisher.example/news",
                site_page(
                    "https://publisher.example/news",
                    "/123456789/mobile/news",
                    &nav,
                ),
            ),
        ]);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &desktop), ("mobile", &mobile)],
            &mut out,
            &mut err,
            &mut io::empty(),
        )
        .expect_err("an all-refused crawl must not write an empty slot array");

        assert!(format!("{error:?}").contains("zero generated slots"));
        let progress = String::from_utf8_lossy(&err);
        for expected in [
            "Auditing desktop [1/?]: /",
            "Auditing desktop: planning site crawl",
            "Auditing desktop [2/2]: /news",
            "Auditing mobile [1/2]: /",
            "Auditing mobile [2/2]: /news",
        ] {
            assert!(
                progress.contains(expected),
                "should report `{expected}` while crawling, got:\n{progress}"
            );
        }
        assert!(
            !String::from_utf8_lossy(&out).contains("Auditing "),
            "progress must remain on stderr"
        );
        assert!(
            progress.contains("skipped refused slot"),
            "the refusal reason should be reported"
        );
        assert_eq!(
            fs::read_to_string(&config_path).expect("read config"),
            original,
            "a refused crawl must preserve the operator config"
        );
    }

    #[test]
    fn a_root_only_site_is_still_collected_on_every_device_profile() {
        // A site whose root offers no crawl targets is audited on the root page
        // alone. If the later profiles never load it, a device split there is
        // invisible and the first profile's literal path gets written as if
        // every device agreed with it.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");

        let desktop = SiteCollector::new(vec![(
            "https://publisher.example/",
            site_page(
                "https://publisher.example/",
                "/123456789/desktop/homepage",
                &[],
            ),
        )]);
        let mobile = SiteCollector::new(vec![(
            "https://publisher.example/",
            site_page(
                "https://publisher.example/",
                "/123456789/mobile/homepage",
                &[],
            ),
        )]);
        let mut out = Vec::new();

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &desktop), ("mobile", &mobile)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("an all-refused crawl must not write an empty slot array");

        assert_eq!(
            mobile.visited.borrow().as_slice(),
            ["https://publisher.example/"],
            "the mobile profile must load the root even when there is nothing else to crawl"
        );
        assert!(format!("{error:?}").contains("zero generated slots"));
        assert_eq!(
            fs::read_to_string(&config_path).expect("read config"),
            original,
            "a root-only refusal must preserve the operator config"
        );
    }

    #[test]
    fn a_crawl_refuses_when_most_pages_are_challenged() {
        // Bot protection serves an interstitial that loads fine and has no ad
        // stack, so it looks like a page with no slots. Writing from that would
        // silently narrow the operator's slot set.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");

        let nav = ["/news", "/deals"];
        let mut blocked_news = site_page("https://publisher.example/news", "/123456789/x", &nav);
        blocked_news.gpt_slots.clear();
        let mut blocked_deals = site_page("https://publisher.example/deals", "/123456789/x", &nav);
        blocked_deals.gpt_slots.clear();
        let collector = SiteCollector::new(vec![
            (
                "https://publisher.example/",
                site_page(
                    "https://publisher.example/",
                    "/123456789/site/homepage",
                    &nav,
                ),
            ),
            ("https://publisher.example/news", blocked_news),
            ("https://publisher.example/deals", blocked_deals),
        ]);
        let mut out = Vec::new();

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("a mostly-challenged crawl should refuse");

        assert!(
            format!("{error:?}").contains("bot protection"),
            "the error should name the likely cause, got {error:?}"
        );
        assert_eq!(
            fs::read_to_string(&config_path).expect("read config"),
            original,
            "a refused run must leave the config untouched"
        );
    }

    #[test]
    fn max_pages_one_restores_single_page_behavior() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(&config_path, loadable_config()).expect("should write config");

        let nav = ["/news", "/deals"];
        let collector = SiteCollector::new(vec![(
            "https://publisher.example/",
            site_page(
                "https://publisher.example/",
                "/123456789/site/homepage",
                &nav,
            ),
        )]);
        let mut out = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget {
                    max_sections: 8,
                    max_pages: 1,
                },
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect("should update from the single page");

        assert_eq!(
            collector.visited.borrow().len(),
            1,
            "max_pages = 1 must not crawl beyond the requested page"
        );
        let written = fs::read_to_string(&config_path).expect("read config");
        let value = toml::from_str::<toml::Value>(&written).expect("valid TOML");
        assert!(
            value["creative_opportunities"]
                .get("section_root")
                .is_none(),
            "one page cannot witness a section, so no rollback-fatal key may be written"
        );
        assert_eq!(
            value["creative_opportunities"]["slot"][0]["gam_unit_path"].as_str(),
            Some("/123456789/site/homepage"),
            "a single page keeps the literal path"
        );
    }

    #[test]
    fn generated_config_loads_through_the_runtime_settings_path() {
        // The end-to-end contract: whatever `generate` writes must survive the
        // same load path the adapter runs at startup. An unloadable config is a
        // full-site outage once pushed, not a degraded ad stack.
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let baseline = loadable_config();
        trusted_server_core::settings::Settings::from_toml(&baseline)
            .expect("test baseline must itself be loadable or the gate is not exercised");
        fs::write(&config_path, &baseline).expect("should write config");
        let collector = FakeCollector::new(collected_page_with_header_slot());
        let mut out = Vec::new();

        run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect("should update slots");

        let written = fs::read_to_string(&config_path).expect("should read config");
        let settings = trusted_server_core::settings::Settings::from_toml(&written)
            .expect("generated config must load through the runtime path");
        let creative = settings
            .creative_opportunities
            .expect("generated config should carry creative opportunities");
        assert_eq!(
            creative.slot.len(),
            1,
            "the discovered slot should be present after a real load"
        );
        assert_eq!(
            creative.slot[0].div_id.as_deref(),
            Some("div-gpt-ad-header")
        );
    }

    #[test]
    fn update_slots_dry_run_does_not_persist_environment_overlay_config() {
        let temp = TempDir::new().expect("should create temp dir");
        let manifest_path = temp.path().join("edgezero.toml");
        let config_path = temp.path().join("trusted-server.toml");
        fs::write(&manifest_path, "[app]\nname = \"trusted-server\"\n")
            .expect("should write manifest");
        let config = EXAMPLE_CONFIG
            .replace(
                "password = \"handler_password\"",
                "password = \"test-admin-password-32-bytes-minimum\"",
            )
            .replace(
                "passphrase = \"ec_passphrase\"",
                "passphrase = \"test-ec-passphrase-32-bytes-minimum\"",
            )
            .replace(
                "proxy_secret = \"publisher_proxy_secret\"",
                "proxy_secret = \"test-proxy-secret-32-bytes-minimum\"",
            );
        let config = format!(
            "{config}\n\
             [[creative_opportunities.slot]]\n\
             id = \"file-only\"\n\
             div_id = \"div-gpt-ad-file\"\n\
             gam_unit_path = \"/123456789/homepage/file\"\n\
             page_patterns = [\"/\"]\n\
             formats = [{{ width = 728, height = 90 }}]\n"
        );
        fs::write(&config_path, &config).expect("should write config");
        let args = AppConfigArgs {
            app_config: Some(config_path.clone()),
            manifest: manifest_path,
            no_env: false,
        };

        temp_env::with_var(
            "TRUSTED_SERVER__CREATIVE_OPPORTUNITIES__GAM_NETWORK_ID",
            Some("987654321"),
            || {
                let effective = crate::app_config::load_settings(&args)
                    .expect("should load effective settings");
                assert_eq!(
                    effective
                        .settings
                        .creative_opportunities
                        .as_ref()
                        .expect("should have creative config")
                        .gam_network_id,
                    "987654321",
                    "test environment should override the network id"
                );
                let loaded = crate::app_config::load_file_settings(&args)
                    .expect("should load file-only settings");
                let mut collected = collected_page();
                collected.gpt_slots = vec![collector::CollectedGptSlot {
                    gam_unit_path: "/123456789/homepage/file".to_string(),
                    div_id: "div-gpt-ad-file".to_string(),
                    sizes: vec![(728, 90)],
                }];
                let collector = FakeCollector::new(collected);
                let mut out = Vec::new();

                run_update_slots(
                    &UpdateSlotsRequest {
                        url: "https://publisher.example/",
                        config_path: &loaded.app_config_path,
                        existing_creative: loaded.settings.creative_opportunities.as_ref(),
                        page_patterns: &[],
                        replace: false,
                        cookies: &[],
                        dry_run: true,
                        yes: false,
                        interactive: false,
                        scroll: false,
                        budget: CrawlBudget::default(),
                    },
                    &[("desktop", &collector)],
                    &mut out,
                    &mut std::io::sink(),
                    &mut io::empty(),
                )
                .expect("should render dry-run update");

                let output = String::from_utf8(out).expect("output should be UTF-8");
                assert!(output.starts_with("--- configured creative opportunities\n"));
                assert!(output.contains("+++ generated creative opportunities\n"));
                assert!(
                    !output.contains("test-admin-password-32-bytes-minimum"),
                    "dry run must not expose unrelated secrets"
                );
                assert!(
                    !output.contains("987654321"),
                    "dry run must not persist environment-only config"
                );
                assert_eq!(
                    fs::read_to_string(&config_path).expect("should re-read config"),
                    config,
                    "dry run must not modify the config file"
                );
            },
        );
    }

    #[test]
    fn update_slots_refuses_to_overwrite_a_config_changed_during_collection() {
        let temp = TempDir::new().expect("should create temp dir");
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        let replacement = format!("{original}\n# edited while the browser was running\n");
        fs::write(&config_path, &original).expect("should write config");
        let collector = MutatingCollector {
            collected: collected_page_with_header_slot(),
            config_path: config_path.clone(),
            replacement: replacement.clone(),
        };

        let error = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: true,
                interactive: false,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut std::io::sink(),
            &mut std::io::sink(),
            &mut io::empty(),
        )
        .expect_err("a stale update should be refused");

        assert!(format!("{error:?}").contains("changed during the browser audit"));
        assert_eq!(
            fs::read_to_string(&config_path).expect("should re-read config"),
            replacement,
            "the concurrent edit must not be overwritten"
        );
    }

    /// The prompt line every interactive confirmation ends with.
    const APPLY_PROMPT: &str = "? [y/N] ";

    /// Write-gate settings for one `run_update_slots` call.
    struct WriteGate<'a> {
        existing_creative: Option<&'a CreativeOpportunitiesConfig>,
        replace: bool,
        dry_run: bool,
        yes: bool,
        interactive: bool,
    }

    /// What a write-gate run returned and printed.
    struct WriteGateRun {
        result: CliResult<()>,
        stdout: String,
        stderr: String,
    }

    /// Runs a header-slot crawl against `config_path` through the write gate.
    fn run_write_gate(
        config_path: &Path,
        gate: &WriteGate<'_>,
        input: &mut dyn BufRead,
    ) -> WriteGateRun {
        let collector = FakeCollector::new(collected_page_with_header_slot());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path,
                existing_creative: gate.existing_creative,
                page_patterns: &[],
                replace: gate.replace,
                cookies: &[],
                dry_run: gate.dry_run,
                yes: gate.yes,
                interactive: gate.interactive,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut out,
            &mut err,
            input,
        );
        WriteGateRun {
            result,
            stdout: String::from_utf8(out).expect("should decode stdout as UTF-8"),
            stderr: String::from_utf8(err).expect("should decode stderr as UTF-8"),
        }
    }

    /// An interactive run with no prior slots, so the crawl changes the config.
    fn interactive_gate() -> WriteGate<'static> {
        WriteGate {
            existing_creative: None,
            replace: false,
            dry_run: false,
            yes: false,
            interactive: true,
        }
    }

    /// A loadable config whose managed fields the header-slot crawl changes.
    fn write_changing_config(temp: &TempDir) -> (std::path::PathBuf, String) {
        let config_path = temp.path().join("trusted-server.toml");
        let original = loadable_config();
        fs::write(&config_path, &original).expect("should write config");
        (config_path, original)
    }

    /// A loadable config already holding the header slot plus an unobserved
    /// sidebar slot, under the crawl's network id.
    fn write_config_with_header_and_sidebar(temp: &TempDir) -> (std::path::PathBuf, String) {
        let config_path = temp.path().join("trusted-server.toml");
        let mut original =
            loadable_config().replace("gam_network_id = \"123456789\"", "gam_network_id = \"222\"");
        original.push_str(
            "\n[[creative_opportunities.slot]]\n\
             id = \"header\"\n\
             div_id = \"div-gpt-ad-header\"\n\
             gam_unit_path = \"/222/homepage/header\"\n\
             page_patterns = [\"/\"]\n\
             formats = [{ width = 728, height = 90 }]\n\n\
             [[creative_opportunities.slot]]\n\
             id = \"sidebar\"\n\
             div_id = \"ad-sidebar\"\n\
             gam_unit_path = \"/222/sidebar\"\n\
             page_patterns = [\"/news/*\"]\n\
             formats = [{ width = 300, height = 250 }]\n",
        );
        fs::write(&config_path, &original).expect("should write config");
        (config_path, original)
    }

    /// Asserts the run declined: a non-zero outcome that says the file was kept.
    fn assert_declined(run: &WriteGateRun, case: &str) {
        let error = run
            .result
            .as_ref()
            .expect_err(&format!("should fail a declined update ({case})"));
        assert!(
            format!("{error:?}").contains("left unchanged"),
            "a decline ({case}) should say the config was left alone, got {error:?}"
        );
    }

    fn read_config(config_path: &Path) -> String {
        fs::read_to_string(config_path).expect("should read config")
    }

    #[test]
    fn update_slots_prompt_shows_target_and_diff_then_writes_after_yes() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let mut input = io::Cursor::new(b"yes\n".to_vec());

        let run = run_write_gate(&config_path, &interactive_gate(), &mut input);

        run.result.expect("should apply a confirmed update");
        let written = read_config(&config_path);
        assert_ne!(
            written, original,
            "a confirmed update should write the config"
        );
        assert!(
            written.contains("div-gpt-ad-header"),
            "the written config should carry the discovered slot, got {written:?}"
        );
        let target = config_path.display().to_string();
        assert!(
            run.stderr.contains(&target),
            "the preview should name the target path, got {:?}",
            run.stderr
        );
        assert!(
            run.stderr.contains("+++ generated creative opportunities")
                && run.stderr.contains("div-gpt-ad-header"),
            "the preview should show the managed-field diff, got {:?}",
            run.stderr
        );
        let diff_at = run
            .stderr
            .find("+++ generated creative opportunities")
            .expect("should print the diff");
        let prompt_at = run
            .stderr
            .find(APPLY_PROMPT)
            .expect("should ask before writing");
        assert!(diff_at < prompt_at, "the diff should precede the prompt");
        assert!(
            !run.stdout.contains("+++"),
            "the prompt preview must stay off stdout, got {:?}",
            run.stdout
        );
        assert!(
            run.stdout.contains("Wrote 1 slot(s)"),
            "should report the write on stdout, got {:?}",
            run.stdout
        );
        assert!(
            !run.stderr.contains("{section} ad-unit template"),
            "a literal-path candidate must not carry a template deploy note, got {:?}",
            run.stderr
        );
    }

    #[test]
    fn update_slots_prompt_accepts_only_an_explicit_yes() {
        for answer in ["y\n", "Y\n", "yes\n", "YES\n", "  yes  \n", "yes"] {
            let temp = TempDir::new().expect("should create temp dir");
            let (config_path, original) = write_changing_config(&temp);
            let mut input = io::Cursor::new(answer.as_bytes().to_vec());

            let run = run_write_gate(&config_path, &interactive_gate(), &mut input);

            run.result.expect("should apply an accepted update");
            assert_ne!(
                read_config(&config_path),
                original,
                "answer {answer:?} should apply the update"
            );
        }
        for answer in [
            "\n",
            "n\n",
            "no\n",
            "yess\n",
            "yes please\n",
            "ye\n",
            "\u{feff}yes\n",
        ] {
            let temp = TempDir::new().expect("should create temp dir");
            let (config_path, original) = write_changing_config(&temp);
            let mut input = io::Cursor::new(answer.as_bytes().to_vec());

            let run = run_write_gate(&config_path, &interactive_gate(), &mut input);

            assert_declined(&run, &format!("answer {answer:?}"));
            assert_eq!(
                read_config(&config_path),
                original,
                "answer {answer:?} should leave the config untouched"
            );
        }
    }

    #[test]
    fn update_slots_prompt_decline_leaves_config_untouched() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let mut input = io::Cursor::new(b"no\n".to_vec());

        let run = run_write_gate(&config_path, &interactive_gate(), &mut input);

        assert_declined(&run, "a declined update");
        assert_eq!(
            read_config(&config_path),
            original,
            "declining should leave the config byte-for-byte unchanged"
        );
        assert!(
            run.stderr.contains(APPLY_PROMPT),
            "should have asked, got {:?}",
            run.stderr
        );
        assert!(
            !run.stdout.contains("Wrote"),
            "a declined update must not report a write, got {:?}",
            run.stdout
        );
        let entries = fs::read_dir(temp.path())
            .expect("should read temp dir")
            .count();
        assert_eq!(entries, 1, "declining should leave no temp file behind");
    }

    #[test]
    fn update_slots_prompt_eof_declines() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);

        let run = run_write_gate(&config_path, &interactive_gate(), &mut io::empty());

        assert_declined(&run, "EOF");
        assert_eq!(
            read_config(&config_path),
            original,
            "EOF should leave the config untouched"
        );
    }

    #[test]
    fn update_slots_without_a_terminal_refuses_unless_preapproved() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let mut input = io::Cursor::new(b"yes\n".to_vec());
        let gate = WriteGate {
            interactive: false,
            ..interactive_gate()
        };

        let run = run_write_gate(&config_path, &gate, &mut input);

        let error = run
            .result
            .expect_err("should refuse a non-interactive run without --yes");
        let message = format!("{error:?}");
        assert!(
            message.contains("--yes") && message.contains("--dry-run"),
            "the refusal should name both ways forward, got {message}"
        );
        assert_eq!(
            read_config(&config_path),
            original,
            "a refused run should leave the config untouched"
        );
        assert_eq!(
            input.position(),
            0,
            "a non-interactive run must not read an answer from piped input"
        );
        assert!(
            !run.stderr.contains(APPLY_PROMPT),
            "a non-interactive run must not prompt, got {:?}",
            run.stderr
        );
        assert!(
            run.stderr.contains("+++ generated creative opportunities"),
            "the refused changes should still be previewed on stderr, got {:?}",
            run.stderr
        );
    }

    #[test]
    fn update_slots_yes_writes_without_prompting() {
        for interactive in [false, true] {
            let temp = TempDir::new().expect("should create temp dir");
            let (config_path, original) = write_changing_config(&temp);
            let mut input = io::Cursor::new(b"no\n".to_vec());
            let gate = WriteGate {
                yes: true,
                interactive,
                ..interactive_gate()
            };

            let run = run_write_gate(&config_path, &gate, &mut input);

            run.result.expect("should apply the update with --yes");
            assert_ne!(
                read_config(&config_path),
                original,
                "--yes should write the config (interactive: {interactive})"
            );
            assert_eq!(
                input.position(),
                0,
                "--yes must not read an answer (interactive: {interactive})"
            );
            assert!(
                !run.stderr.contains(APPLY_PROMPT),
                "--yes must not prompt (interactive: {interactive}), got {:?}",
                run.stderr
            );
        }
    }

    #[test]
    fn update_slots_replace_warns_before_the_prompt() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_config_with_header_and_sidebar(&temp);
        let existing = crate::commands::audit::creative_config(&original, &config_path)
            .expect("should parse config")
            .expect("should have creative opportunities");
        let mut input = io::Cursor::new(b"n\n".to_vec());
        let gate = WriteGate {
            existing_creative: Some(&existing),
            replace: true,
            ..interactive_gate()
        };

        let run = run_write_gate(&config_path, &gate, &mut input);

        assert_declined(&run, "a declined --replace");
        assert_eq!(
            read_config(&config_path),
            original,
            "a declined replace must keep every configured slot"
        );
        let warning_at = run
            .stderr
            .find("--replace discards")
            .expect("should warn about what --replace discards");
        let prompt_at = run
            .stderr
            .find(APPLY_PROMPT)
            .expect("should still ask before writing");
        assert!(
            warning_at < prompt_at,
            "the --replace warning should precede the prompt, got {:?}",
            run.stderr
        );
        assert!(
            run.stderr.contains("hand-written"),
            "the warning should say hand-written fields are lost, got {:?}",
            run.stderr
        );
        assert!(
            run.stderr
                .lines()
                .any(|line| line.starts_with('-') && line.contains("sidebar")),
            "the preview should show the pruned slot as removed, got {:?}",
            run.stderr
        );
    }

    #[test]
    fn update_slots_without_replace_does_not_warn_about_replace() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, _) = write_changing_config(&temp);

        let run = run_write_gate(&config_path, &interactive_gate(), &mut io::empty());

        assert_declined(&run, "a declined update");
        assert!(
            !run.stderr.contains("--replace discards"),
            "a merge must not carry the --replace warning, got {:?}",
            run.stderr
        );
    }

    #[test]
    fn update_slots_unchanged_candidate_neither_prompts_nor_writes() {
        for interactive in [false, true] {
            let temp = TempDir::new().expect("should create temp dir");
            let (config_path, original) = write_config_with_header_and_sidebar(&temp);
            let existing = crate::commands::audit::creative_config(&original, &config_path)
                .expect("should parse config")
                .expect("should have creative opportunities");
            let modified_before = fs::metadata(&config_path)
                .and_then(|metadata| metadata.modified())
                .expect("should read config mtime");
            let mut input = io::Cursor::new(b"yes\n".to_vec());
            let gate = WriteGate {
                existing_creative: Some(&existing),
                interactive,
                ..interactive_gate()
            };

            let run = run_write_gate(&config_path, &gate, &mut input);

            run.result
                .expect("should succeed for an unchanged candidate without --yes");
            assert_eq!(
                read_config(&config_path),
                original,
                "an unchanged candidate must not rewrite the config"
            );
            assert_eq!(
                fs::metadata(&config_path)
                    .and_then(|metadata| metadata.modified())
                    .expect("should read config mtime"),
                modified_before,
                "an unchanged candidate must not replace the file"
            );
            assert_eq!(input.position(), 0, "nothing to apply means no prompt");
            assert!(
                run.stderr
                    .contains("No managed creative-opportunity changes"),
                "should report that there is nothing to apply, got {:?}",
                run.stderr
            );
            assert!(
                !run.stdout.contains("Wrote"),
                "should not report a write, got {:?}",
                run.stdout
            );
        }
    }

    #[test]
    fn update_slots_dry_run_never_prompts() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let mut input = io::Cursor::new(b"yes\n".to_vec());
        let gate = WriteGate {
            dry_run: true,
            ..interactive_gate()
        };

        let run = run_write_gate(&config_path, &gate, &mut input);

        run.result.expect("should render the dry run");
        assert_eq!(
            read_config(&config_path),
            original,
            "dry run must stay read-only"
        );
        assert_eq!(input.position(), 0, "dry run must not read an answer");
        assert!(
            !run.stderr.contains(APPLY_PROMPT),
            "dry run must not prompt, got {:?}",
            run.stderr
        );
        assert!(
            run.stdout
                .starts_with("--- configured creative opportunities\n"),
            "dry run should keep its stdout diff, got {:?}",
            run.stdout
        );
    }

    /// Input that edits the config while the operator is "reading" the prompt,
    /// then answers yes.
    struct EditingAnswer {
        config_path: std::path::PathBuf,
        replacement: String,
        answer: io::Cursor<Vec<u8>>,
        edited: bool,
    }

    impl io::Read for EditingAnswer {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let available = self.fill_buf()?;
            let count = available.len().min(buffer.len());
            buffer[..count].copy_from_slice(&available[..count]);
            self.consume(count);
            Ok(count)
        }
    }

    impl BufRead for EditingAnswer {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if !self.edited {
                self.edited = true;
                fs::write(&self.config_path, &self.replacement)?;
            }
            self.answer.fill_buf()
        }

        fn consume(&mut self, amount: usize) {
            self.answer.consume(amount);
        }
    }

    #[test]
    fn update_slots_refuses_to_overwrite_a_config_changed_during_the_prompt() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let replacement = format!("{original}\n# edited while the prompt was open\n");
        let mut input = EditingAnswer {
            config_path: config_path.clone(),
            replacement: replacement.clone(),
            answer: io::Cursor::new(b"yes\n".to_vec()),
            edited: false,
        };

        let run = run_write_gate(&config_path, &interactive_gate(), &mut input);

        assert!(input.edited, "the prompt should have read an answer");
        let error = run
            .result
            .expect_err("should refuse an update confirmed against a stale file");
        assert!(
            format!("{error:?}").contains("refusing to overwrite"),
            "the refusal should say the file changed, got {error:?}"
        );
        assert_eq!(
            read_config(&config_path),
            replacement,
            "the edit made during the prompt must not be overwritten"
        );
    }

    #[test]
    fn update_slots_does_not_ask_to_apply_a_config_changed_during_the_crawl() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let replacement = format!("{original}\n# edited while the browser was running\n");
        let collector = MutatingCollector {
            collected: collected_page_with_header_slot(),
            config_path: config_path.clone(),
            replacement: replacement.clone(),
        };
        let mut input = io::Cursor::new(b"yes\n".to_vec());
        let mut err = Vec::new();

        let result = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: false,
                interactive: true,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut io::sink(),
            &mut err,
            &mut input,
        );

        let stderr = String::from_utf8(err).expect("should decode stderr as UTF-8");
        let error = result.expect_err("should refuse an update built from a stale file");
        assert!(
            format!("{error:?}").contains("refusing to overwrite"),
            "the refusal should say the file changed, got {error:?}"
        );
        assert!(
            !stderr.contains(APPLY_PROMPT),
            "a write already certain to be refused must not be offered, got {stderr:?}"
        );
        assert_eq!(
            input.position(),
            0,
            "a stale file should be refused before an answer is read"
        );
        assert_eq!(
            read_config(&config_path),
            replacement,
            "the edit made during the crawl must not be overwritten"
        );
    }

    #[test]
    fn update_slots_prompt_treats_a_non_utf8_answer_as_a_decline() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let mut input = io::Cursor::new(b"\xffyes\n".to_vec());

        let run = run_write_gate(&config_path, &interactive_gate(), &mut input);

        assert_declined(&run, "a non-UTF-8 answer");
        assert_eq!(
            read_config(&config_path),
            original,
            "a non-UTF-8 answer should leave the config untouched"
        );
    }

    #[test]
    fn update_slots_prompt_escapes_page_controlled_text_in_the_preview() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let mut collected = collected_page_with_header_slot();
        collected.gpt_slots[0].div_id = "div-gpt-ad-\u{202e}redaeh".to_string();
        let collector = FakeCollector::new(collected);
        let mut err = Vec::new();

        let result = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: false,
                interactive: true,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut io::sink(),
            &mut err,
            &mut io::empty(),
        );

        let stderr = String::from_utf8(err).expect("should decode stderr as UTF-8");
        assert!(
            stderr.contains("+++ generated creative opportunities"),
            "the run should reach the preview, got {result:?} with {stderr:?}"
        );
        assert!(
            !stderr.contains('\u{202e}'),
            "a page-supplied bidi override must not reach the terminal, got {stderr:?}"
        );
        assert!(
            stderr.contains("\\u{202E}"),
            "the override should be shown escaped, got {stderr:?}"
        );
        assert_eq!(
            read_config(&config_path),
            original,
            "EOF at the prompt should leave the config untouched"
        );
    }

    #[test]
    fn update_slots_declined_template_omits_the_deploy_order_note() {
        let temp = TempDir::new().expect("should create temp dir");
        let (config_path, original) = write_changing_config(&temp);
        let collector = templated_site_collector();
        let mut input = io::Cursor::new(b"n\n".to_vec());
        let mut err = Vec::new();

        let result = run_update_slots(
            &UpdateSlotsRequest {
                url: "https://publisher.example/",
                config_path: &config_path,
                existing_creative: None,
                page_patterns: &[],
                replace: false,
                cookies: &[],
                dry_run: false,
                yes: false,
                interactive: true,
                scroll: false,
                budget: CrawlBudget::default(),
            },
            &[("desktop", &collector)],
            &mut io::sink(),
            &mut err,
            &mut input,
        );

        let stderr = String::from_utf8(err).expect("should decode stderr as UTF-8");
        result.expect_err("should fail a declined update");
        assert!(
            stderr.contains("+section_root = "),
            "the preview should show the templated candidate, got {stderr:?}"
        );
        let note = stderr
            .find(PREVIEW_TEMPLATE_NOTE)
            .expect("the preview should warn about deploy order before asking");
        let prompt = stderr
            .find(APPLY_PROMPT)
            .expect("the run should reach the prompt");
        assert!(
            note < prompt,
            "the deploy-order warning should precede the question, got {stderr:?}"
        );
        assert!(
            !stderr.contains("this config now uses"),
            "a declined write must not claim the config now uses a template, got {stderr:?}"
        );
        assert_eq!(
            read_config(&config_path),
            original,
            "a declined template should leave the config untouched"
        );
    }

    #[test]
    fn managed_creative_projection_parse_error_does_not_echo_config_source() {
        let source = "[publisher]\norigin_url = \"https://origin-private.example.com/internal\n";

        let error = managed_creative_projection(source).expect_err("should reject invalid TOML");

        assert!(
            !error.contains("origin-private.example.com"),
            "should not echo config source text: {error}"
        );
        assert!(
            error.contains("at line 2, column "),
            "should report the error location: {error}"
        );
    }
}
