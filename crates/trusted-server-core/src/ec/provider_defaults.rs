//! Built-in defaults for each identity provider kind.
//!
//! A publisher lists a kind under `[[ec.identity_providers]]` and adds only
//! the values the vendor assigned to them. Every field left out of the entry
//! takes its default from [`KindDefaults`]:
//!
//! - `id` defaults to the kind.
//! - `endpoint`, `allowed_domains`, `sources` and `tcf_vendor_id` default to
//!   the table's values. A written field replaces its default.
//! - Every default source gets an `[[ec.partners]]` entry generated from the
//!   table, unless the publisher writes one with the same `source_domain`.
//!   Writing `sources` replaces the default sources and their generated
//!   partners.
//!
//! On GDPR traffic, IDs from a known kind's default sources reach bidders
//! only with that vendor's TCF consent, whether or not the kind is listed
//! (see [`crate::ec::registry::PartnerRegistry::from_ec`]).
//!
//! The table lives in core, not in the provider crate, because defaults are
//! applied while settings load and core validates them before any provider
//! is built. The provider crate checks that every registered kind has an
//! entry here.
//!
//! Values the vendor assigns to each publisher (ID5 `partner_id`, `LiveRamp`
//! `placement_id`, secret tokens) have no default, and neither do values
//! that differ by publisher (the UID2 operator).

use core::num::NonZeroU16;

use crate::settings::EcPartner;

/// Built-in defaults for one identity provider kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindDefaults {
    /// The provider `kind` these defaults apply to.
    pub kind: &'static str,
    /// Name of the `[[ec.partners]]` entries generated for the default
    /// sources.
    pub partner_name: &'static str,
    /// Lookup endpoint, for kinds that make lookups at a fixed vendor URL.
    pub endpoint: Option<&'static str>,
    /// Hosts the coordinator may call; covers `endpoint`.
    pub allowed_domains: &'static [&'static str],
    /// EID sources the kind writes.
    pub sources: &'static [&'static str],
    /// IAB Global Vendor List ID of the vendor, when it is registered there.
    pub tcf_vendor_id: Option<u16>,
    /// `atype` of the generated `[[ec.partners]]` entries.
    pub openrtb_atype: i32,
}

impl KindDefaults {
    /// The TCF vendor ID as the type provider config uses.
    #[must_use]
    pub fn tcf_vendor_id(&self) -> Option<NonZeroU16> {
        self.tcf_vendor_id.and_then(NonZeroU16::new)
    }

    /// The `[[ec.partners]]` entry generated for `source`, sent to bidders.
    #[must_use]
    pub fn partner_for(&self, source: &str) -> EcPartner {
        EcPartner::generated(self.partner_name, source, self.openrtb_atype)
    }
}

/// One entry per registered provider kind except `pull-sync`, which comes
/// only from `[[ec.partners]]`.
///
/// A value goes in only when it is the same for every publisher; see
/// `docs/guide/configuration.md` for where each one comes from.
pub const KIND_DEFAULTS: &[KindDefaults] = &[
    KindDefaults {
        kind: "sharedid",
        partner_name: "SharedID",
        endpoint: None,
        allowed_domains: &[],
        sources: &["pubcid.org"],
        // The publisher's own first-party ID: no vendor to consent to.
        tcf_vendor_id: None,
        openrtb_atype: 1,
    },
    KindDefaults {
        kind: "id5",
        partner_name: "ID5",
        // The server-side fetch endpoint ID5 documents. Prebid's browser
        // module calls the browser endpoint, `/g/v2`, instead.
        endpoint: Some("https://api.id5-sync.com/gs/v2"),
        allowed_domains: &["api.id5-sync.com"],
        sources: &["id5-sync.com"],
        tcf_vendor_id: Some(131),
        openrtb_atype: 1,
    },
    KindDefaults {
        kind: "liveintent",
        partner_name: "LiveIntent",
        endpoint: Some("https://idx.liadm.com/idex"),
        allowed_domains: &["idx.liadm.com"],
        // The source of the default `nonId` attribute; other attributes need
        // their sources written.
        sources: &["liveintent.com"],
        tcf_vendor_id: Some(148),
        openrtb_atype: 3,
    },
    KindDefaults {
        kind: "liveramp",
        partner_name: "LiveRamp",
        // The ATS envelope lookup is opt-in and needs a `placement_id`.
        endpoint: None,
        allowed_domains: &[],
        // The source Prebid's `identityLink` module and LiveRamp's ATS
        // envelopes use.
        sources: &["liveramp.com"],
        tcf_vendor_id: Some(97),
        openrtb_atype: 3,
    },
    KindDefaults {
        kind: "connectid",
        partner_name: "Yahoo ConnectID",
        endpoint: None,
        allowed_domains: &[],
        sources: &["yahoo.com"],
        tcf_vendor_id: Some(25),
        openrtb_atype: 3,
    },
    KindDefaults {
        kind: "uid2",
        partner_name: "UID2",
        // The refresh endpoint depends on the operator and region.
        endpoint: None,
        allowed_domains: &[],
        sources: &["uidapi.com"],
        // UID2 is withheld where GDPR applies, so it has no TCF vendor.
        tcf_vendor_id: None,
        openrtb_atype: 3,
    },
    KindDefaults {
        kind: "criteo",
        partner_name: "Criteo",
        endpoint: None,
        allowed_domains: &[],
        sources: &["criteo.com"],
        tcf_vendor_id: Some(91),
        openrtb_atype: 1,
    },
    KindDefaults {
        kind: "unifiedid",
        partner_name: "Unified ID",
        endpoint: None,
        allowed_domains: &[],
        sources: &["adserver.org"],
        tcf_vendor_id: Some(21),
        openrtb_atype: 1,
    },
];

/// The built-in defaults for `kind`, if it has any.
#[must_use]
pub fn defaults_for(kind: &str) -> Option<&'static KindDefaults> {
    KIND_DEFAULTS.iter().find(|defaults| defaults.kind == kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn kinds_and_sources_are_unique() {
        let mut kinds = HashSet::new();
        let mut sources = HashSet::new();
        for defaults in KIND_DEFAULTS {
            assert!(
                kinds.insert(defaults.kind),
                "should list `{}` once",
                defaults.kind
            );
            for source in defaults.sources {
                assert!(sources.insert(*source), "should claim `{source}` once");
            }
        }
    }

    #[test]
    fn default_endpoints_are_allowed_and_sources_are_valid() {
        for defaults in KIND_DEFAULTS {
            if let Some(endpoint) = defaults.endpoint {
                let url = url::Url::parse(endpoint).expect("should parse default endpoint");
                assert_eq!(
                    url.scheme(),
                    "https",
                    "should use https for `{}`",
                    defaults.kind
                );
                assert!(
                    defaults
                        .allowed_domains
                        .contains(&url.host_str().expect("should have a host")),
                    "should allow the endpoint host of `{}`",
                    defaults.kind
                );
            }
            for source in defaults.sources {
                EcPartner::validate_source_domain(source).expect("should be a valid source");
            }
            if let Some(id) = defaults.tcf_vendor_id {
                assert_ne!(id, 0, "should not use vendor ID 0");
            }
        }
    }
}
