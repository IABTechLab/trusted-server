//! EC response finalization.
//!
//! Centralizes post-routing EC behavior so all handlers get consistent cookie
//! and KV semantics. Every browser-driven KV write goes through the
//! navigation's single page-load write ([`KvIdentityGraph::commit_page_load`]),
//! so a request without a navigation permit never writes. The exceptions are a
//! consent withdrawal, whose tombstone is written on any request, the
//! navigation's after-response follow-up write, the EIDs an `/auction`
//! request body carries, which fill a live row in one conditional write of
//! their own in the shared auction endpoint, and partner identify's lazy
//! cluster evaluation, which saves `cluster_size` to a live row in one
//! best-effort conditional write that also renews the row's TTL.

use std::collections::BTreeSet;

use edgezero_core::body::Body as EdgeBody;
use http::{Response, header};

use super::consent::{ec_consent_granted, ec_consent_withdrawn};
use crate::consent::{ConsentContext, allows_eid_persistence};
use crate::constants::{COOKIE_TS_EC, COOKIE_TS_EC_PULL_COMPLETE, COOKIE_TS_EIDS_MIRROR};
use crate::settings::Settings;

use super::EcContext;
use super::cookies::{append_cookie, expire_ec_cookie, set_ec_cookie};
use super::eid_types::UnixSeconds;
use super::generation::{generate_ec_id, is_valid_ec_id};
use super::kv::{KvIdentityGraph, PartnerIdUpdate};
use super::kv_types::KvEntry;
use super::mirror::{
    MirrorCookie, build_mirror, current_carried_mirror, mirror_consent, mirror_sources,
};
use super::page_load::{PageLoadWrite, RowChange};
use super::prebid_eids::collect_eid_updates;
use super::registry::{PartnerConfig, PartnerRegistry};
use super::sharedid::{
    SharedIdRequest, SharedIdWriteBackTime, apply_sharedid_write_back, created_sharedid_update,
    drop_opted_out_sharedid_updates, expire_sharedid_on_denied_consent, is_sharedid_source,
};
use super::write_plan::{WritePlanInput, plan_write};
use super::{EcKvSnapshot, checked_current_timestamp, log_id};

// The EID mirror keeps its independent one-year lifetime.
const MIRROR_COOKIE_MAX_AGE: i32 = 365 * 24 * 60 * 60;

/// TS-managed response headers tied to EC identity output.
const EC_RESPONSE_HEADERS: &[&str] = &[
    "x-ts-ec",
    "x-ts-eids",
    "x-ts-ec-consent",
    "x-ts-eids-truncated",
];

/// Finalizes EC response behavior for all routes.
///
/// Applies withdrawal handling, browser EID ingestion, provider lookup
/// results, orphan recovery and cookie writes for new EC generation.
///
/// The identity row is written at most once, and only when the request
/// carries a navigation permit (see [`super::page_load`]) and the final
/// response is not a redirect. Without a permit a newly generated EC is not
/// issued.
///
/// Consent withdrawal is the one exception: on any request carrying the EC
/// cookie, the browser response clears the EC cookie immediately and the KV
/// tombstone is the authoritative revocation marker.
///
/// `request` carries the inputs read from the request before routing (see
/// [`FinalizeRequest`]).
///
/// Returns the mirror decision applied to the response, or `None` when the
/// mirror cookie is left untouched. A [`MirrorCookie::Set`] is returned even
/// when the request already carried that value and no `Set-Cookie` is sent.
pub async fn ec_finalize_response(
    settings: &Settings,
    ec_context: &mut EcContext,
    kv: Option<&KvIdentityGraph>,
    registry: &PartnerRegistry,
    request: &FinalizeRequest<'_>,
    response: &mut Response<EdgeBody>,
) -> Option<MirrorCookie> {
    ec_finalize_response_with_document(settings, ec_context, kv, registry, request, response, false)
        .await
}

/// Finalizes identity with response-local publisher-document authorization.
///
/// Returns the mirror decision, as [`ec_finalize_response`] does.
pub(crate) async fn ec_finalize_response_with_document(
    settings: &Settings,
    ec_context: &mut EcContext,
    kv: Option<&KvIdentityGraph>,
    registry: &PartnerRegistry,
    request: &FinalizeRequest<'_>,
    response: &mut Response<EdgeBody>,
    document: bool,
) -> Option<MirrorCookie> {
    let navigation = finalize_response_inner(
        settings, ec_context, kv, registry, request, response, document,
    )
    .await;
    let mirror = apply_mirror(ec_context, registry, navigation, request.now, response);
    expire_retired_pull_marker(ec_context, response);
    mirror
}

/// Request inputs [`ec_finalize_response`] reads besides the [`EcContext`].
#[derive(Debug, Clone, Copy)]
pub struct FinalizeRequest<'a> {
    /// The raw value of the `ts-eids` cookie, extracted from the request
    /// *before* routing consumes it.
    pub eids_cookie: Option<&'a str>,
    /// The request's `SharedID` cookies. An opt-out drops every `SharedID`
    /// update read from the request; on a navigation the response writes the
    /// cookies back from the EC record under the `SharedID` consent rules.
    pub sharedid: &'a SharedIdRequest,
    /// The request time, read once per request and only for a navigation
    /// with an eligible response. The page-load write and the mirror use it.
    /// `None` when it was not read or the clock could not be read: the
    /// navigation then writes no row, and its mirror is only expired, never
    /// set (see [`ec_finalize_response`]). A nonnavigation may independently
    /// read time only to expire a carried mirror for known matching-row
    /// provider opt-out memory; failure expires that mirror, never sets it.
    pub now: Option<UnixSeconds>,
}

/// Sets or expires the mirror cookie (spec §10). Best effort.
///
/// Navigations rebuild it from the row as it stands after the page-load
/// write: the committed row is stored as the `Present` snapshot, so
/// [`super::EcKvSnapshot::entry_for`] returns it, or the read snapshot when no
/// write landed. Without EC and EID consent it is expired on any response
/// whose request carried it.
///
/// The cookie is only expired when the request carried it, and only set when
/// its value differs from the one the request carried, so responses that
/// leave the mirror as it was stay free of `Set-Cookie` and keep their
/// cacheability. Every UID's `exp` is capped at the start of the current UTC
/// day plus 30 days, or plus its source's UID lifetime, so a rebuilt
/// mirror's `exp` moves daily; a carried mirror that differs only by such an
/// earlier `exp`, at least 7 days away, is kept instead
/// ([`current_carried_mirror`]). An unchanged returning reader therefore
/// gets a mirror `Set-Cookie` only when a UID nears its `exp`, about once
/// every 23 days for UIDs at the 30-day cap.
///
/// A navigation whose clock read failed (`now` is `None`) cannot build a
/// mirror from a live row, since UID liveness and `exp` depend on the time,
/// so it never sets or re-sets one then. A missing or withdrawn row needs no
/// time: it still expires a carried mirror.
///
/// Where the mirror cannot be rebuilt (non-navigations, or a navigation
/// without a readable row, or with a live row and no clock), a carried mirror
/// is expired when the request denies TCF vendor consent to a vendor gating
/// any mirrored partner it holds, when a provider excludes such a partner's
/// source on this GDPR visit, or when a provider's cookies on this request
/// record an opt-out for it. A known matching row also expires a carried
/// mirror containing an enabled owner's remembered opt-out, even if delivery
/// or mirroring has since been disabled. Nonnavigations
/// read checked time only for that case; clock failure expires that carried
/// mirror. A navigation's failed clock expires the same relevant carried mirror
/// without retrying time. Otherwise the
/// mirror is left untouched.
///
/// Returns the decision, or `None` when the cookie is left untouched. A
/// [`MirrorCookie::Set`] is returned even when the carried value already
/// matches and no `Set-Cookie` is emitted.
fn apply_mirror(
    ec_context: &EcContext,
    registry: &PartnerRegistry,
    navigation: bool,
    now: Option<UnixSeconds>,
    response: &mut Response<EdgeBody>,
) -> Option<MirrorCookie> {
    let decision = if ec_context.partner_ids_opted_out() || !mirror_consent(ec_context.consent()) {
        MirrorCookie::Expire
    } else if navigation
        && let Some(row) = mirror_row(ec_context)
        && let Some(decision) = rebuild_mirror(row, ec_context, registry, now)
    {
        // Keep a carried mirror whose only difference is an earlier `exp`
        // that is not yet near.
        match (decision, ec_context.mirror_cookie(), now) {
            (MirrorCookie::Set(rebuilt), Some(carried), Some(now)) => {
                MirrorCookie::Set(current_carried_mirror(carried, &rebuilt, now).unwrap_or(rebuilt))
            }
            (decision, _, _) => decision,
        }
    } else if mirror_provider_policy_denied(ec_context, registry, navigation, now) {
        // The mirror cannot be rebuilt here, and it may hold UIDs of a
        // provider whose TCF vendor consent is now denied, whose source is
        // excluded on this GDPR visit or whose cookies now record an opt-out.
        MirrorCookie::Expire
    } else {
        if navigation {
            log::debug!(
                "Leaving the mirror cookie untouched: identity row or clock is unavailable"
            );
        }
        return None;
    };
    match &decision {
        MirrorCookie::Set(value) if ec_context.mirror_cookie() == Some(value.as_str()) => {}
        MirrorCookie::Set(value) => append_cookie(
            response,
            &format!(
                "{COOKIE_TS_EIDS_MIRROR}={}; Path=/; Secure; SameSite=Lax; Max-Age={MIRROR_COOKIE_MAX_AGE}",
                value.as_str()
            ),
        ),
        MirrorCookie::Expire => expire_mirror_cookie(ec_context, response),
    }
    Some(decision)
}

/// Expires a carried mirror without reading a record or creating identity.
pub(crate) fn expire_mirror_cookie(ec_context: &EcContext, response: &mut Response<EdgeBody>) {
    if ec_context.mirror_cookie_present() {
        append_cookie(
            response,
            &format!("{COOKIE_TS_EIDS_MIRROR}=; Path=/; Secure; SameSite=Lax; Max-Age=0"),
        );
    }
}

/// Rebuilds the mirror from `row` on a navigation.
///
/// A missing or withdrawn row expires the mirror whatever the time. A live
/// row needs `now` to judge UID liveness and `exp`; without it the mirror
/// cannot be rebuilt and `None` is returned.
fn rebuild_mirror(
    row: Option<&KvEntry>,
    ec_context: &EcContext,
    registry: &PartnerRegistry,
    now: Option<UnixSeconds>,
) -> Option<MirrorCookie> {
    match (row.filter(|row| row.consent.ok), now) {
        (None, _) => Some(MirrorCookie::Expire),
        (Some(row), Some(now)) => Some(build_mirror(Some(row), ec_context, registry, now)),
        (Some(_), None) => None,
    }
}

/// Whether a carried mirror holds a source withheld by provider policy.
///
/// Existing request consent, region and cookie denials need no row or clock.
/// Remembered opt-outs use only the matching snapshot already held by this
/// request. A relevant nonnavigation may read the clock once to expire a
/// carried mirror; failed navigation time is never retried. Either clock
/// failure expires only this carried mirror once the relevant matching-row
/// enabled-owner memory has been established.
fn mirror_provider_policy_denied(
    ec_context: &EcContext,
    registry: &PartnerRegistry,
    navigation: bool,
    now: Option<UnixSeconds>,
) -> bool {
    mirror_provider_policy_denied_with_clock(ec_context, registry, navigation, now, || {
        checked_current_timestamp().map(UnixSeconds::new)
    })
}

fn mirror_provider_policy_denied_with_clock(
    ec_context: &EcContext,
    registry: &PartnerRegistry,
    navigation: bool,
    now: Option<UnixSeconds>,
    read_clock: impl FnOnce() -> Option<UnixSeconds>,
) -> bool {
    let Some(value) = ec_context.mirror_cookie() else {
        return false;
    };
    let row = ec_context
        .ec_value()
        .and_then(|id| ec_context.kv_snapshot().entry_for(id));
    let mirrored = |partner: &PartnerConfig| partner.bidstream_enabled && partner.mirror_enabled;
    let denied = |partner: &PartnerConfig| {
        mirrored(partner)
            && (partner.owner_vendor_consent_denied(ec_context.consent())
                || partner.excluded_for(ec_context.consent())
                || ec_context.source_opted_out_in_cookies(&partner.source_domain))
    };
    let request_denied = registry.in_config_order().any(denied);
    if !request_denied && row.is_none_or(|row| row.opt_outs.is_empty()) {
        return false;
    }
    let sources = mirror_sources(value);
    if request_denied
        && sources.as_ref().is_none_or(|sources| {
            sources
                .iter()
                .any(|source| registry.find_by_source_domain(source).is_some_and(denied))
        })
    {
        return true;
    }
    let Some(row) = row else {
        return false;
    };
    let holds_source = |partner: &PartnerConfig| {
        sources.as_ref().is_none_or(|sources| {
            sources.iter().any(|source| {
                registry
                    .get(source)
                    .is_some_and(|held| held.source_domain == partner.source_domain)
                    || (is_sharedid_source(source.trim().trim_end_matches('.'))
                        && is_sharedid_source(&partner.source_domain))
            })
        })
    };
    let deadline = registry
        .in_config_order()
        .filter(|partner| holds_source(partner))
        .filter_map(|partner| registry.source_owner_opt_out_until(&partner.source_domain, row))
        .filter(|until| until.get() > 0)
        .max();
    let Some(deadline) = deadline else {
        return false;
    };
    match now {
        Some(now) => deadline > now,
        None if navigation => true,
        None => read_clock().is_none_or(|now| deadline > now),
    }
}

/// The row the mirror is built from.
///
/// Returns `Some(None)` when there is authoritatively no row (no EC or a
/// missing row), and `None` when the row is unknown because the read failed
/// or never happened.
fn mirror_row(ec_context: &EcContext) -> Option<Option<&KvEntry>> {
    let Some(ec_id) = ec_context.ec_value() else {
        return Some(None);
    };
    let snapshot = ec_context.kv_snapshot();
    match snapshot {
        EcKvSnapshot::Present { .. } | EcKvSnapshot::Missing { .. }
            if snapshot.belongs_to(ec_id) =>
        {
            Some(snapshot.entry_for(ec_id))
        }
        _ => None,
    }
}

/// Expires a leftover pull-sync completeness marker; the marker is retired.
fn expire_retired_pull_marker(ec_context: &EcContext, response: &mut Response<EdgeBody>) {
    if ec_context.pull_marker_present() {
        append_cookie(
            response,
            &format!(
                "{COOKIE_TS_EC_PULL_COMPLETE}=; Path=/; Secure; SameSite=Lax; Max-Age=0; HttpOnly"
            ),
        );
    }
}

async fn finalize_response_inner(
    settings: &Settings,
    ec_context: &mut EcContext,
    kv: Option<&KvIdentityGraph>,
    registry: &PartnerRegistry,
    request: &FinalizeRequest<'_>,
    response: &mut Response<EdgeBody>,
    document: bool,
) -> bool {
    let FinalizeRequest {
        eids_cookie,
        sharedid,
        now,
    } = *request;
    let (permit, after_response) = ec_context
        .take_navigation_permit()
        .and_then(|permit| permit.confirm_with_after_response(response.status()))
        .unzip();
    let navigation = permit.is_some();
    let consent_allows_ec = ec_consent_granted(ec_context.consent());
    let consent_withdrawn = ec_consent_withdrawn(ec_context.consent());

    if !consent_allows_ec || sharedid.opted_out() {
        expire_sharedid_on_denied_consent(settings, sharedid, response);
    }
    if !consent_allows_ec {
        finalize_unusable_consent(
            settings,
            ec_context,
            kv,
            registry,
            consent_withdrawn,
            response,
        )
        .await;
        return navigation;
    }

    let mut page_write_allows_renewal = true;
    if let (Some(graph), Some(ec_id)) = (kv, ec_context.ec_value().map(str::to_owned)) {
        let collected = if !ec_context.partner_ids_opted_out()
            && (ec_context.eid_sync_source().is_some() || ec_context.ec_generated())
        {
            drop_opted_out_sharedid_updates(
                collect_eid_updates(
                    eids_cookie,
                    sharedid.readable_value(),
                    ec_context.client_eids(),
                    registry,
                ),
                sharedid,
            )
        } else {
            Vec::new()
        };
        let had_eid_updates = !collected.is_empty();
        let mut collected = collected;
        // A reader with no SharedID anywhere gets one in this write.
        if navigation && let Some(created) = created_sharedid_update(sharedid, registry) {
            collected.push(created);
        }
        let updates = gate_eid_updates_by_consent(collected, ec_context.consent());
        // Without the request time the row's timestamps and UID liveness
        // cannot be judged, so the navigation writes nothing rather than
        // writing time 0, and issues no generated EC: a cookie is never
        // issued without a record.
        let page_write_ok = if let Some(now) = now {
            let commit = PageLoadCommit {
                settings,
                graph,
                registry,
                ec_id: &ec_id,
                updates: &updates,
                had_eid_updates,
                now,
            };
            if ec_context.ec_generated() {
                commit_generated(&commit, ec_context, permit, response).await
            } else if ec_context.ec_was_present() {
                commit_returning(&commit, ec_context, permit, response).await
            } else {
                false
            }
        } else {
            if navigation {
                log::warn!("Skipping the page-load write: the clock is unavailable");
            }
            false
        };
        page_write_allows_renewal = page_write_ok;
        // The follow-up write is allowed only once consent allows the EC and
        // the page-load write succeeded or had nothing to change. An EC minted
        // on this navigation gets none: after-response lookups never run for
        // it, so the runner need not read its row to refuse them.
        if page_write_ok
            && !ec_context.ec_generated()
            && let Some(after_response) = after_response
        {
            ec_context.set_after_response_permit(after_response);
        }
        // Write-back reads the row as the page-load write left it.
        if navigation && !sharedid.opted_out() {
            apply_sharedid_write_back(
                settings,
                ec_context,
                graph,
                registry,
                sharedid,
                SharedIdWriteBackTime::Finalize(now),
                response,
            )
            .await;
        }
    } else if ec_context.ec_generated() {
        // Do not emit a generated EC when there is no KV graph: that would
        // mint a browser cookie with no backing identity-graph row.
        log::info!("Skipping generated EC response write because KV graph is unavailable");
    }
    if settings.ec.sliding_refresh
        && document
        && navigation
        && !consent_withdrawn
        && page_write_allows_renewal
    {
        renew_returning_cookie(settings, ec_context, response);
    }
    navigation
}

/// Reissues a held cookie without record I/O after the existing document/write gates.
fn renew_returning_cookie(
    settings: &Settings,
    context: &EcContext,
    response: &mut Response<EdgeBody>,
) {
    if context.ec_generated() {
        return;
    }
    // Preserve origin deletions and replacements rather than undoing them.
    if response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .any(|value| {
            let name = value
                .as_bytes()
                .split(|byte| *byte == b'=')
                .next()
                .unwrap_or_default();
            name.trim_ascii() == COOKIE_TS_EC.as_bytes()
        })
    {
        return;
    }
    let Some(ec_id) = context
        .existing_cookie_ec_id()
        .filter(|id| Some(*id) == context.ec_value() && is_valid_ec_id(id))
    else {
        return;
    };
    let snapshot = context.kv_snapshot();
    let state_allows_renewal = matches!(snapshot, EcKvSnapshot::NotRead)
        || snapshot
            .entry_for(ec_id)
            .is_some_and(|entry| entry.consent.ok);
    if state_allows_renewal {
        set_ec_cookie(settings, response, ec_id);
    }
}

/// Shared inputs for the navigation's single write.
struct PageLoadCommit<'a> {
    settings: &'a Settings,
    graph: &'a KvIdentityGraph,
    registry: &'a PartnerRegistry,
    ec_id: &'a str,
    /// Browser ingest, already consent-gated.
    updates: &'a [PartnerIdUpdate],
    /// Whether the request carried EID data before consent gating.
    had_eid_updates: bool,
    /// The request time.
    now: UnixSeconds,
}

impl PageLoadCommit<'_> {
    /// Plans the row change for `ec_id` against `snapshot`.
    fn plan(
        &self,
        ec_context: &EcContext,
        ec_id: &str,
        snapshot: &EcKvSnapshot,
        new_entry: Option<&KvEntry>,
    ) -> Option<RowChange> {
        plan_write(&WritePlanInput {
            ec_id,
            snapshot,
            new_entry,
            browser_ingest: self.updates,
            lookups: ec_context.lookup_results(),
            registry: self.registry,
            now: self.now,
        })
    }
}

fn present_snapshot(ec_id: &str, entry: KvEntry) -> EcKvSnapshot {
    EcKvSnapshot::Present {
        ec_id: ec_id.to_owned(),
        entry: Box::new(entry),
        generation: None,
    }
}

/// Creates the row of a newly generated EC and issues its cookie on success.
///
/// Returns whether the row was created.
async fn commit_generated(
    commit: &PageLoadCommit<'_>,
    ec_context: &mut EcContext,
    permit: Option<PageLoadWrite>,
    response: &mut Response<EdgeBody>,
) -> bool {
    let Some(new_entry) = ec_context.take_pending_entry() else {
        log::warn!("Skipping generated EC cookie because no pending row was built");
        return false;
    };
    let Some(permit) = permit else {
        log::info!("Skipping generated EC: not a page-load navigation");
        return false;
    };
    let Some(RowChange::Create(entry)) = commit.plan(
        ec_context,
        commit.ec_id,
        ec_context.kv_snapshot(),
        Some(&new_entry),
    ) else {
        log::warn!("Skipping generated EC: no row change was planned");
        return false;
    };
    // A collision retries with a fresh ID inside the one page-load write.
    let outcome = commit
        .graph
        .commit_page_load_create(permit, (commit.ec_id.to_owned(), entry), || {
            fresh_create_candidate(commit, ec_context, &new_entry)
        })
        .await;
    match outcome {
        Ok((ec_id, committed)) => {
            let snapshot = present_snapshot(&ec_id, committed);
            ec_context.replace_with_generated(ec_id, snapshot);
            set_ec_cookie_on_response(commit.settings, ec_context, response);
            true
        }
        Err(report) => {
            log::warn!(
                "Page-load write failed for new EC '{}': {}",
                log_id(commit.ec_id),
                report.current_context()
            );
            false
        }
    }
}

/// Builds a create candidate for a fresh EC ID: the ID and the row planned
/// for it from `new_entry`.
///
/// Returns `None` when no ID can be generated or no create is planned.
fn fresh_create_candidate(
    commit: &PageLoadCommit<'_>,
    ec_context: &EcContext,
    new_entry: &KvEntry,
) -> Option<(String, KvEntry)> {
    let Some(client_ip) = ec_context.client_ip() else {
        log::warn!("Fresh EC ID skipped because client IP is unavailable");
        return None;
    };
    let ec_id = generate_ec_id(commit.settings, client_ip)
        .inspect_err(|err| log::warn!("Fresh EC ID generation failed: {err:?}"))
        .ok()?;
    let missing = EcKvSnapshot::Missing {
        ec_id: ec_id.clone(),
    };
    match commit.plan(ec_context, &ec_id, &missing, Some(new_entry)) {
        Some(RowChange::Create(entry)) => Some((ec_id, entry)),
        _ => {
            log::warn!("Fresh EC ID skipped: no row creation was planned");
            None
        }
    }
}

/// Applies a returning EC's page-load write, or recovers an orphaned EC.
///
/// Returns whether the row is live afterwards: written, recovered, or left
/// unchanged because there was nothing to write.
async fn commit_returning(
    commit: &PageLoadCommit<'_>,
    ec_context: &mut EcContext,
    permit: Option<PageLoadWrite>,
    response: &mut Response<EdgeBody>,
) -> bool {
    let Some(permit) = permit else {
        return false;
    };
    // An unread snapshot is read only when this navigation has something to
    // write, or when consent gating emptied real EID data on a request that
    // may still need orphan recovery. A navigation with nothing to do costs
    // no KV operation.
    let has_changes = !commit.updates.is_empty() || !ec_context.lookup_results().is_empty();
    if matches!(ec_context.kv_snapshot(), EcKvSnapshot::NotRead)
        && (has_changes || (commit.had_eid_updates && ec_context.recovery_eligible()))
    {
        let snapshot = commit.graph.load_snapshot(commit.ec_id).await;
        ec_context.set_kv_snapshot(snapshot);
    }
    if matches!(ec_context.kv_snapshot(), EcKvSnapshot::Missing { .. }) {
        return ec_context.recovery_eligible()
            && confirm_then_recover_orphaned_ec(commit, ec_context, permit, response).await;
    }
    if matches!(ec_context.kv_snapshot(), EcKvSnapshot::Failed { .. }) {
        return false;
    }
    update_returning(commit, ec_context, permit).await
}

/// Writes the planned update for a returning EC whose row snapshot is held.
///
/// Returns `false` when a planned write failed, or when there was nothing to
/// write because the row is withdrawn.
async fn update_returning(
    commit: &PageLoadCommit<'_>,
    ec_context: &mut EcContext,
    permit: PageLoadWrite,
) -> bool {
    let Some(change) = commit.plan(ec_context, commit.ec_id, ec_context.kv_snapshot(), None) else {
        // Nothing to write. A withdrawn row is not live and must not unlock
        // the follow-up write.
        return ec_context
            .kv_snapshot()
            .entry_for(commit.ec_id)
            .is_none_or(|entry| entry.consent.ok);
    };
    match commit
        .graph
        .commit_page_load(permit, commit.ec_id, change)
        .await
    {
        Ok(committed) => {
            ec_context.set_kv_snapshot(present_snapshot(commit.ec_id, committed));
            true
        }
        Err(report) => {
            log::info!(
                "Page-load write skipped for '{}': {}",
                log_id(commit.ec_id),
                report.current_context()
            );
            false
        }
    }
}

/// Withholds EID-derived KV updates when consent does not allow EID
/// persistence, on top of the Purpose 1 (EC) gate `ec_finalize_response`
/// already enforces before reaching this point.
///
/// `consent_allows_ec` only requires Purpose 1 (device storage), but EIDs
/// additionally require Purpose 4 (personalized ads) — the same rule
/// [`gate_eids_by_consent`](crate::consent::gate_eids_by_consent) applies to
/// the outbound `/auction` bid request, evaluated here through
/// [`allows_eid_persistence`]. Without this, a user who denies Purpose 4
/// would have their EIDs correctly stripped from the bid request but still
/// written to the identity graph from the `ts-eids`/`sharedId` cookies.
fn gate_eid_updates_by_consent(
    updates: Vec<PartnerIdUpdate>,
    consent: &ConsentContext,
) -> Vec<PartnerIdUpdate> {
    if updates.is_empty() || allows_eid_persistence(consent) {
        return updates;
    }
    log::debug!(
        "EC KV: withholding {} EID updates, EID consent (TCF Purpose 1 + 4) missing",
        updates.len()
    );
    Vec::new()
}

/// Replaces a proven-orphaned EC with a new ID whose row is created by this
/// navigation's single write. An ID collision retries with a fresh ID, up to
/// [`MAX_CREATE_ATTEMPTS`] attempts; when all fail the orphan stays in place
/// for a later navigation.
///
/// [`MAX_CREATE_ATTEMPTS`]: super::kv::MAX_CREATE_ATTEMPTS
async fn recover_orphaned_ec(
    commit: &PageLoadCommit<'_>,
    ec_context: &mut EcContext,
    permit: PageLoadWrite,
    response: &mut Response<EdgeBody>,
) {
    let orphan_id = commit.ec_id.to_owned();
    let mut new_entry = KvEntry::new(
        ec_context.consent(),
        ec_context.geo_info(),
        commit.now.get(),
        &commit.settings.publisher.domain,
    );
    new_entry.device = ec_context
        .device_signals()
        .map(super::device::DeviceSignals::to_kv_device);

    let Some(first) = fresh_create_candidate(commit, ec_context, &new_entry) else {
        log::warn!("Orphan EC recovery skipped: no replacement ID could be built");
        ec_context.set_kv_snapshot(EcKvSnapshot::Failed { ec_id: orphan_id });
        return;
    };
    let outcome = commit
        .graph
        .commit_page_load_create(permit, first, || {
            fresh_create_candidate(commit, ec_context, &new_entry)
        })
        .await;
    match outcome {
        Ok((new_id, committed)) => {
            let snapshot = present_snapshot(&new_id, committed);
            ec_context.replace_with_generated(new_id, snapshot);
            set_ec_cookie_on_response(commit.settings, ec_context, response);
        }
        Err(report) => {
            log::warn!(
                "Orphan EC recovery write failed: {}",
                report.current_context()
            );
            ec_context.set_kv_snapshot(EcKvSnapshot::Failed { ec_id: orphan_id });
        }
    }
}

/// Proves an orphaned cookie is genuinely absent before rotating it.
///
/// Rotation abandons a year-lived identity graph and its accumulated EIDs, so
/// it must never run on a stale read. The origin-overlapped preload reads the
/// row while the publisher origin is still in flight, and edge data stores are
/// eventually consistent: a recently created live key can read `Missing` at a
/// POP that has not converged. Two point reads do not fix that — both can be
/// stale — so absence has to be *proved*, not observed twice:
///
/// - a row that became visible after the origin round trip is adopted, and the
///   navigation's single write is planned against it; it is never rotated;
/// - a second miss is escalated to
///   [`key_exists_confirmed`](KvIdentityGraph::key_exists_confirmed), which
///   reads the primary data source. Only a proven-absent key rotates;
/// - a key the store still lists is left alone: the point reads were stale, so
///   the identity stays intact and recovery is retried on a later navigation;
/// - neither a read failure nor a failed existence check is a miss, and neither
///   rotates.
///
/// Returns whether the navigation's write succeeded or had nothing to change,
/// which is what allows the after-response follow-up write.
async fn confirm_then_recover_orphaned_ec(
    commit: &PageLoadCommit<'_>,
    ec_context: &mut EcContext,
    permit: PageLoadWrite,
    response: &mut Response<EdgeBody>,
) -> bool {
    let confirmed = commit.graph.load_snapshot(commit.ec_id).await;
    match confirmed {
        EcKvSnapshot::Present { .. } => {
            // The row became visible after the origin round trip: adopt it and
            // plan the navigation's write against it rather than rotating a
            // valid identity.
            ec_context.set_kv_snapshot(confirmed);
            update_returning(commit, ec_context, permit).await
        }
        EcKvSnapshot::Missing { .. } => match commit.graph.key_exists_confirmed(commit.ec_id).await
        {
            Ok(false) => {
                recover_orphaned_ec(commit, ec_context, permit, response).await;
                matches!(ec_context.kv_snapshot(), EcKvSnapshot::Present { .. })
            }
            Ok(true) => {
                log::warn!(
                    "Orphan EC recovery skipped: both point reads missed a row the store still \
                     lists; leaving the identity intact for a later navigation"
                );
                false
            }
            Err(err) => {
                log::warn!("Orphan EC recovery skipped: existence check failed: {err:?}");
                false
            }
        },
        // A failed or not-read confirmation is not an authoritative miss: leave
        // the existing snapshot in place and do not rotate an unconfirmed miss.
        EcKvSnapshot::Failed { .. } | EcKvSnapshot::NotRead => false,
    }
}

/// Sets the EC cookie on response when an EC ID is available.
pub fn set_ec_cookie_on_response(
    settings: &Settings,
    ec_context: &EcContext,
    response: &mut Response<EdgeBody>,
) {
    if let Some(ec_id) = ec_context.ec_value() {
        set_ec_cookie(settings, response, ec_id);
    }
}

/// Removes EC-specific response headers.
///
/// In addition to the fixed [`EC_RESPONSE_HEADERS`], this also strips dynamic
/// `X-ts-<source_domain>` headers for registered partners. Other `x-ts-*`
/// headers are intentionally preserved because they may be set by non-EC middleware.
fn clear_ec_headers_on_response(
    response: &mut Response<EdgeBody>,
    registry: Option<&PartnerRegistry>,
) {
    for header in EC_RESPONSE_HEADERS {
        response.headers_mut().remove(*header);
    }

    if let Some(registry) = registry {
        for partner in registry.all() {
            response
                .headers_mut()
                .remove(partner_response_header(&partner.source_domain).as_str());
        }
    }
}

fn partner_response_header(source_domain: &str) -> String {
    format!("x-ts-{source_domain}")
}

/// Clears EC cookie and removes EC-specific response headers.
///
/// Used when the request carries an explicit withdrawal signal.
pub fn clear_ec_on_response(settings: &Settings, response: &mut Response<EdgeBody>) {
    expire_ec_cookie(settings, response);
    clear_ec_headers_on_response(response, None);
}

/// Finalizes a response whose consent does not currently permit an EC.
///
/// Covers explicit revocation and fail-closed cases alike, such as missing geo
/// or undecodable consent input: EC response headers always come off. Only an
/// explicit withdrawal with an EC cookie tombstones the row, so a visitor who
/// has simply not decided yet is not stripped of an identity they already
/// hold.
///
/// The tombstone is a privacy write outside the one-write-per-page-load rule:
/// it is written on any finalized request (`/auction`, a redirect, a request
/// without Fetch Metadata), so a withdrawal never waits for a later
/// navigation. The EC cookie is expired even when a tombstone fails: a failed
/// or unavailable tombstone is logged and marks a consent-update response
/// failed (503).
async fn finalize_unusable_consent(
    settings: &Settings,
    ec_context: &mut EcContext,
    kv: Option<&KvIdentityGraph>,
    registry: &PartnerRegistry,
    consent_withdrawn: bool,
    response: &mut Response<EdgeBody>,
) {
    clear_ec_headers_on_response(response, Some(registry));

    if !(consent_withdrawn && ec_context.cookie_was_present()) {
        return;
    }

    expire_ec_cookie(settings, response);

    let ids_to_withdraw = withdrawal_ec_ids(ec_context);

    // The identity-graph tombstone is the authoritative withdrawal marker.
    // A consent-update acknowledgment must reflect failed/unavailable writes.
    let mut withdrawal_failed = !ids_to_withdraw.is_empty() && kv.is_none();
    if let Some(graph) = kv {
        for ec_id in &ids_to_withdraw {
            // The graph hands back the post-withdrawal snapshot, so post-send
            // work that reads the context sees the tombstone just written.
            // Only the active ID has a snapshot in the context to correct.
            let initial = if ec_context.kv_snapshot().belongs_to(ec_id) {
                ec_context.kv_snapshot().clone()
            } else {
                EcKvSnapshot::NotRead
            };
            let outcome = graph.tombstone_existing_from_snapshot(ec_id, initial).await;
            // The browser cookie is already cleared, so a failed tombstone
            // leaves a live row that server-side consumers still read as
            // consented. Report every failure, including the non-active cookie
            // ID whose outcome is not retained on the request context.
            if matches!(outcome, EcKvSnapshot::Failed { .. }) {
                withdrawal_failed = true;
                log::warn!(
                    "EC withdrawal tombstone failed for '{}': the identity-graph row may \
                     still be live with consent granted",
                    log_id(ec_id)
                );
            }
            if ec_context.ec_value() == Some(ec_id.as_str()) {
                ec_context.set_kv_snapshot(outcome);
            }
        }
    }
    if withdrawal_failed {
        super::consent_update::mark_reconciliation_failed(response);
    }
}

/// The EC IDs a withdrawal applies to: the cookie's and the active one.
fn withdrawal_ec_ids(ec_context: &EcContext) -> BTreeSet<String> {
    [ec_context.existing_cookie_ec_id(), ec_context.ec_value()]
        .into_iter()
        .flatten()
        .filter(|ec_id| is_valid_ec_id(ec_id))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use base64::Engine as _;

    use std::cell::Cell;
    use std::num::NonZeroU16;
    use std::rc::Rc;
    use std::sync::Mutex;

    use error_stack::Report;

    use super::*;
    use crate::consent::jurisdiction::Jurisdiction;
    use crate::consent::types::{ConsentContext, ConsentSource};
    use crate::ec::EidSyncSource;
    use crate::ec::coordinator::results::{
        DropCounts, LookupResults, LookupStatus, OptOutMemory, ProviderLookup, RetryAction,
    };
    use crate::ec::eid_types::{AgentType, EidFields, Expiry, ProviderId, SourceDomain, UidValue};
    use crate::ec::kv::MAX_CREATE_ATTEMPTS;
    use crate::ec::kv_backend::test_support::InMemoryEcKv;
    use crate::ec::kv_backend::{
        EcKvLookup, EcKvStore, EcKvWrite, EcKvWriteMode, EcKvWriteOutcome,
    };
    use crate::ec::kv_types::KvPartnerId;
    use crate::ec::kv_types::{KvEid, KvUid};
    use crate::ec::mirror::MirrorValue;
    use crate::ec::page_load::NavigationPermit;
    use crate::ec::sharedid::SharedIdStorage;
    use crate::error::TrustedServerError;
    use crate::openrtb::{Eid, Uid};
    use crate::redacted::Redacted;
    use crate::settings::EcPartner;
    use crate::test_support::tests::consent_granting_vendors;
    use crate::test_support::tests::{create_test_settings, purpose_one_only_consent};

    /// Start of a UTC day, for tests that fix the request time.
    const MIRROR_DAY_START: u64 = 1_767_225_600;

    /// The request time tests finalize at, and seed rows and expiries from:
    /// a minute into [`MIRROR_DAY_START`].
    const NOW_SECS: u64 = MIRROR_DAY_START + 60;

    /// [`NOW_SECS`] as the request time finalize receives.
    const NOW: Option<UnixSeconds> = Some(UnixSeconds::new(NOW_SECS));

    fn empty_response() -> Response<EdgeBody> {
        Response::builder()
            .status(200)
            .body(EdgeBody::empty())
            .expect("should build test response")
    }

    fn set_header(response: &mut Response<EdgeBody>, name: &str, value: &str) {
        response.headers_mut().insert(
            http::header::HeaderName::from_bytes(name.as_bytes())
                .expect("should parse header name"),
            HeaderValue::from_str(value).expect("should parse header value"),
        );
    }

    fn get_header<'a>(response: &'a Response<EdgeBody>, name: &str) -> Option<&'a HeaderValue> {
        response.headers().get(name)
    }

    fn get_header_str<'a>(response: &'a Response<EdgeBody>, name: &str) -> Option<&'a str> {
        response.headers().get(name).and_then(|v| v.to_str().ok())
    }

    fn make_context(
        ec_value: Option<&str>,
        cookie_ec_value: Option<&str>,
        ec_was_present: bool,
        ec_generated: bool,
        jurisdiction: Jurisdiction,
    ) -> EcContext {
        let consent = ConsentContext {
            jurisdiction,
            source: ConsentSource::Cookie,
            ..Default::default()
        };

        make_context_with_consent(
            ec_value,
            cookie_ec_value,
            ec_was_present,
            ec_generated,
            consent,
        )
    }

    fn make_context_with_consent(
        ec_value: Option<&str>,
        cookie_ec_value: Option<&str>,
        ec_was_present: bool,
        ec_generated: bool,
        consent: ConsentContext,
    ) -> EcContext {
        EcContext::new_for_test_with_cookie(
            ec_value.map(str::to_owned),
            cookie_ec_value.map(str::to_owned),
            ec_was_present,
            ec_generated,
            consent,
        )
    }

    fn sample_ec_id(suffix: &str) -> String {
        format!("{}.{suffix}", "a".repeat(64))
    }

    fn make_partner(source_domain: &str) -> EcPartner {
        EcPartner {
            name: format!("Partner {source_domain}"),
            source_domain: source_domain.to_owned(),
            openrtb_atype: EcPartner::default_openrtb_atype(),
            bidstream_enabled: true,
            mirror_enabled: false,
            uid_lifetime_days: None,
            api_token: Some(Redacted::new(format!(
                "token-{source_domain}-32-bytes-minimum-value"
            ))),
            batch_rate_limit: EcPartner::default_batch_rate_limit(),
            pull_sync_enabled: false,
            pull_sync_url: None,
            pull_sync_allowed_domains: vec![],
            pull_sync_ttl_sec: EcPartner::default_pull_sync_ttl_sec(),
            pull_sync_rate_limit: EcPartner::default_pull_sync_rate_limit(),
            ts_pull_token: None,
        }
    }

    #[test]
    fn clear_ec_on_response_removes_headers_and_expires_cookie() {
        let settings = create_test_settings();
        let mut response = empty_response();
        set_header(&mut response, "x-ts-ec", "abc");
        set_header(&mut response, "x-ts-eids", "[]");
        set_header(&mut response, "x-ts-unrelated", "keep-me");

        clear_ec_on_response(&settings, &mut response);

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "should remove x-ts-ec"
        );
        assert!(
            get_header(&response, "x-ts-eids").is_none(),
            "should remove x-ts-eids"
        );
        assert_eq!(
            get_header_str(&response, "x-ts-unrelated"),
            Some("keep-me"),
            "should preserve unrelated x-ts headers without a partner registry"
        );

        let set_cookie = get_header(&response, "set-cookie")
            .expect("should append Set-Cookie for expiry")
            .to_str()
            .expect("should render set-cookie as utf-8");

        assert!(
            set_cookie.contains("Max-Age=0"),
            "should expire the EC cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_does_not_create_a_row_for_an_unheld_identity() {
        let settings = create_test_settings();
        // The cookie value is chosen by the client, so a withdrawal naming an
        // identity this deployment never issued must not put a row in the
        // identity graph.
        let ec_id = sample_ec_id("zz9999");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&ec_id), Some(&ec_id), true, false, consent);
        let kv = KvIdentityGraph::in_memory("test-store");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();
        let registry = PartnerRegistry::from_config(&[]).expect("should build registry");

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&kv),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            kv.get(&ec_id).await.expect("should read back").is_none(),
            "should not write a tombstone for an identity that was never issued"
        );
        assert!(
            matches!(ec_context.kv_snapshot(), EcKvSnapshot::Missing { .. }),
            "should record the confirmed missing identity"
        );
        let set_cookie = get_header_str(&response, "set-cookie").unwrap_or_default();
        assert!(
            set_cookie.contains("Max-Age=0"),
            "should still expire the browser cookie, which is the primary enforcement"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_tombstones_a_held_identity() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("held01");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&ec_id), Some(&ec_id), true, false, consent);
        let kv = KvIdentityGraph::stale_lookup("test-store", 1);
        kv.create(
            &ec_id,
            &crate::ec::kv_types::KvEntry::minimal("p.example", "uid", 1),
        )
        .await
        .expect("should seed the identity");
        ec_context.set_kv_snapshot(kv.load_snapshot(&ec_id).await);
        ec_context.set_eid_sync_source(EidSyncSource::Auction);
        assert!(matches!(
            ec_context.kv_snapshot(),
            EcKvSnapshot::Missing { .. }
        ));
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();
        let registry = PartnerRegistry::from_config(&[]).expect("should build registry");

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&kv),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (entry, _) = kv
            .get(&ec_id)
            .await
            .expect("should read back")
            .expect("should still hold the identity");
        assert!(
            !entry.consent.ok,
            "a genuine withdrawal must still tombstone the identity"
        );
        let snapshot_entry = ec_context
            .kv_snapshot()
            .entry_for(&ec_id)
            .expect("should replace the stale miss with a tombstone snapshot");
        assert!(!snapshot_entry.consent.ok && snapshot_entry.ids.is_empty());
        assert_eq!(ec_context.kv_snapshot().generation_for(&ec_id), None);
        assert!(
            ec_context.take_after_response_permit().is_none(),
            "should not allow after-response lookups after a withdrawal"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn non_regulated_tc_refusal_expires_and_tombstones_existing_ec() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("deny01");
        assert!(is_valid_ec_id(&ec_id), "should seed a valid held EC");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            tcf: Some(
                crate::consent::tcf::decode_tc_string(
                    "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                )
                .expect("should decode synthetic Purpose 1 refusal"),
            ),
            ..Default::default()
        };
        let mut context =
            make_context_with_consent(Some(&ec_id), Some(&ec_id), true, false, consent);
        let kv = KvIdentityGraph::in_memory("test-store");
        kv.create(
            &ec_id,
            &crate::ec::kv_types::KvEntry::minimal("publisher.example.com", "uid", 1),
        )
        .await
        .expect("should seed held EC");
        let registry = PartnerRegistry::from_config(&[]).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut context,
            Some(&kv),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header_str(&response, "set-cookie")
                .expect("should expire held EC")
                .contains("Max-Age=0"),
            "should delete browser EC"
        );
        let (entry, _) = kv
            .get(&ec_id)
            .await
            .expect("should read identity")
            .expect("should retain tombstone");
        assert!(
            !entry.consent.ok && entry.ids.is_empty(),
            "should tombstone held identity after refusal"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_still_expires_the_cookie_when_the_store_is_unavailable() {
        // Cookie expiry is the primary enforcement, so it has to survive a
        // store that cannot answer at all — the case where the identity-graph
        // marker is exactly what goes missing.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("dead01");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&ec_id), Some(&ec_id), true, false, consent);
        ec_context.set_kv_snapshot(EcKvSnapshot::Present {
            ec_id: ec_id.clone(),
            entry: Box::new(live_entry()),
            generation: Some(1),
        });
        let kv = KvIdentityGraph::failing("test-store");
        let mut response = empty_response();
        set_header(&mut response, "x-ts-ec", "stale");
        let registry = PartnerRegistry::from_config(&[]).expect("should build registry");

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&kv),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let set_cookie = get_header_str(&response, "set-cookie").unwrap_or_default();
        assert!(
            set_cookie.contains("Max-Age=0"),
            "should expire the EC cookie even when the store is unavailable: {set_cookie}"
        );
        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "should still strip EC response headers"
        );
        assert!(
            matches!(ec_context.kv_snapshot(), EcKvSnapshot::Failed { .. }),
            "should invalidate the live snapshot when withdrawal cannot be confirmed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_clears_cookie_and_headers() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("aBc123");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&ec_id), Some(&ec_id), true, false, consent);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();
        set_header(&mut response, "x-ts-ec", "stale");
        set_header(&mut response, "x-ts-eids", "[]");
        set_header(&mut response, "x-ts-ssp.example.com", "partner-uid-123");
        set_header(&mut response, "x-ts-unrelated", "keep-me");

        let partners = vec![make_partner("ssp.example.com")];
        let test_registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &test_registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "withdrawal should clear x-ts-ec header"
        );
        assert!(
            get_header(&response, "x-ts-eids").is_none(),
            "withdrawal should clear x-ts-eids header"
        );
        assert!(
            get_header(&response, "x-ts-ssp.example.com").is_none(),
            "withdrawal should clear registered partner header"
        );
        assert_eq!(
            get_header_str(&response, "x-ts-unrelated"),
            Some("keep-me"),
            "withdrawal should preserve unrelated x-ts header"
        );
        let set_cookie = get_header(&response, "set-cookie")
            .expect("withdrawal should expire cookie")
            .to_str()
            .expect("set-cookie should be utf-8");
        assert!(
            set_cookie.contains("Max-Age=0"),
            "withdrawal should set Max-Age=0"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_returning_user_with_cookie_mismatch_sets_no_header_or_cookie() {
        let settings = create_test_settings();
        let active_ec = sample_ec_id("activ1");
        let cookie_ec = sample_ec_id("cook1e");
        let mut ec_context = make_context(
            Some(&active_ec),
            Some(&cookie_ec),
            true,
            false,
            Jurisdiction::NonRegulated,
        );
        let mut response = empty_response();

        let test_registry = PartnerRegistry::empty();
        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &test_registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "returning user should not set x-ts-ec"
        );
        assert!(
            get_header(&response, "set-cookie").is_none(),
            "returning user should not refresh or repair cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_returning_user_sets_no_header_or_cookie() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("mtch01");
        let mut ec_context = make_context(
            Some(&ec_id),
            Some(&ec_id),
            true,
            false,
            Jurisdiction::NonRegulated,
        );
        let mut response = empty_response();

        let test_registry = PartnerRegistry::empty();
        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &test_registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "returning user should not set x-ts-ec"
        );
        assert!(
            get_header(&response, "set-cookie").is_none(),
            "returning user should not refresh cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_generated_ec_without_kv_skips_cookie_and_header() {
        let settings = create_test_settings();
        let generated_ec = sample_ec_id("gen123");
        let mut ec_context = make_context(
            Some(&generated_ec),
            None,
            false,
            true,
            Jurisdiction::NonRegulated,
        );
        let mut response = empty_response();

        let test_registry = PartnerRegistry::empty();
        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &test_registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "generated EC without KV should not set response header"
        );
        assert!(
            get_header(&response, "set-cookie").is_none(),
            "generated EC without KV should not set cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_rotates_orphaned_cookie_to_new_backed_ec() {
        let settings = create_test_settings();
        let orphaned_ec = sample_ec_id("orphn1");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context = EcContext::new_for_test_with_ip(
            Some(orphaned_ec.clone()),
            consent,
            Some("192.0.2.10".to_owned()),
        );
        ec_context.set_recovery_eligible(true);
        ec_context.set_kv_snapshot(EcKvSnapshot::Missing {
            ec_id: orphaned_ec.clone(),
        });
        let graph = KvIdentityGraph::in_memory("test_store");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let replacement = ec_context.ec_value().expect("should rotate orphan");
        assert_ne!(replacement, orphaned_ec);
        assert!(
            graph
                .get(replacement)
                .await
                .expect("should read replacement")
                .is_some(),
            "replacement cookie should have a backing row"
        );
        assert!(
            get_header(&response, "set-cookie").is_some(),
            "should emit replacement cookie after persistence"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_recovers_orphaned_ec_when_purpose_four_denial_empties_updates() {
        // Regression test: this request has real EID data (a configured
        // partner and a captured client EID), but TCF Purpose 4 denial gates
        // it away, emptying the update list. That must not also suppress the
        // snapshot refresh that orphan recovery depends on. Without a
        // preloaded snapshot (a non-GET publisher navigation never calls
        // `should_preload_ec_snapshot`), the context starts at `NotRead`; only
        // an actual KV read can prove the row is missing and let recovery run.
        //
        // This is distinct from `finalize_not_read_snapshot_does_not_rotate`,
        // which covers a request with no EID data at all (nothing gated it
        // away) and must still not rotate.
        let settings = create_test_settings();
        let orphaned_ec = sample_ec_id("orphn2");
        let purpose1_only_consent = purpose_one_only_consent();
        let mut ec_context = EcContext::new_for_test_with_ip(
            Some(orphaned_ec.clone()),
            purpose1_only_consent,
            Some("192.0.2.11".to_owned()),
        );
        ec_context.set_recovery_eligible(true);
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        ec_context.set_client_eids(vec![Eid::new(
            "id5-sync.com".to_owned(),
            vec![Uid {
                id: "ID5_should_not_persist".to_owned(),
                atype: Some(1),
                ext: None,
            }],
        )]);
        let partners = vec![make_partner("id5-sync.com")];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let graph = KvIdentityGraph::in_memory("test_store");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let replacement = ec_context.ec_value().expect(
            "should rotate the orphan even though Purpose 4 denial emptied the gated update list",
        );
        assert_ne!(replacement, &orphaned_ec);
        let (stored, _) = graph
            .get(replacement)
            .await
            .expect("should read replacement")
            .expect("replacement cookie should have a backing row");
        assert!(
            get_header(&response, "set-cookie").is_some(),
            "should emit replacement cookie after persistence"
        );
        assert!(
            !stored.ids.contains_key("id5-sync.com"),
            "denied Purpose 4 EID must not be persisted even on the recovered row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_returning_user_subresource_does_not_persist_eid_updates() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("subeid");
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row");
        let mut ec_context =
            returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, false);
        let partners = vec![make_partner("sharedid.org")];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::with_value_for_test("shared-cookie-id"),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert!(
            !stored.ids.contains_key("sharedid.org"),
            "a subresource response must not persist request EID cookies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_persists_returning_user_eid_updates_only_on_navigation() {
        // `/_ts/page-bids` belongs to a page load whose navigation already
        // made the write, so it never receives a permit (spec D1).
        for (source, suffix, cookie_id, permit) in [
            (
                EidSyncSource::Navigation,
                "naveid",
                "navigation-cookie-id",
                true,
            ),
            (
                EidSyncSource::PageBids,
                "spaeid",
                "page-bids-cookie-id",
                false,
            ),
        ] {
            let settings = create_test_settings();
            let ec_id = sample_ec_id(suffix);
            let graph = KvIdentityGraph::in_memory("test_store");
            let live = KvEntry::new(
                &granting_consent(),
                None,
                NOW_SECS,
                &settings.publisher.domain,
            );
            graph
                .create(&ec_id, &live)
                .await
                .expect("should seed the live row");
            // A recovery-eligible context is a navigation and carries a permit.
            let mut ec_context =
                returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, permit);
            ec_context.set_eid_sync_source(source);
            let partners = vec![make_partner("sharedid.org")];
            let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
            let mut response = empty_response();

            ec_finalize_response(
                &settings,
                &mut ec_context,
                Some(&graph),
                &registry,
                &FinalizeRequest {
                    eids_cookie: None,
                    sharedid: &SharedIdRequest::with_value_for_test(cookie_id),
                    now: NOW,
                },
                &mut response,
            )
            .await;

            let (stored, _) = graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .expect("should keep the row");
            assert_eq!(
                stored.ids.get("sharedid.org").map(|id| id.uid.as_str()),
                permit.then_some(cookie_id),
                "{source} should persist the returning-user EID cookie only with a permit"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_generated_ec_persists_eid_updates() {
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint a new EC");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let partners = vec![make_partner("sharedid.org")];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::with_value_for_test("generated-cookie-id"),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should create the row");
        assert_eq!(
            stored.ids.get("sharedid.org").map(|id| id.uid.as_str()),
            Some("generated-cookie-id"),
            "should ingest the browser EID in the create"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_auction_transient_miss_does_not_persist_eid_updates() {
        // `/auction` writes only its body EIDs, and only to a row it read
        // live; its cookie EIDs are persisted only by the page load's
        // navigation write, whatever its snapshot says.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("named1");
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row the endpoint lookup missed");
        let mut ec_context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Missing {
                ec_id: ec_id.clone(),
            },
            false,
        );
        ec_context.set_eid_sync_source(EidSyncSource::Auction);
        let partners = vec![make_partner("sharedid.org")];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::with_value_for_test("shared-cookie-id"),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &ec_id, &response);
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert!(
            stored.ids.is_empty(),
            "an auction request must leave the row unchanged"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_never_persists_auction_body_eids() {
        // The shared endpoint persists explicit body EIDs. Finalization alone
        // must not ingest body or cookie EIDs carried by an auction context.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("cleids1");
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row this request updates");
        let snapshot = graph.load_snapshot(&ec_id).await;
        assert!(
            matches!(
                &snapshot,
                EcKvSnapshot::Present {
                    generation: Some(_),
                    ..
                }
            ),
            "should exercise finalization with a live row and usable generation"
        );
        let mut ec_context = returning_user_context(&ec_id, snapshot, false);
        ec_context.set_eid_sync_source(EidSyncSource::Auction);
        // Only `first.example.com` "fit" in the (simulated) trimmed cookie;
        // `second.example.com` was dropped by the browser's size cap.
        let eids_cookie = base64::engine::general_purpose::STANDARD.encode(
            serde_json::to_vec(&serde_json::json!([
                {"source": "first.example.com", "uids": [{"id": "first-cookie-uid", "atype": 1}]}
            ]))
            .expect("should serialize test cookie payload"),
        );
        ec_context.set_client_eids(vec![
            Eid::new(
                "first.example.com".to_owned(),
                vec![Uid {
                    id: "first-body-uid".to_owned(),
                    atype: Some(1),
                    ext: None,
                }],
            ),
            Eid::new(
                "second.example.com".to_owned(),
                vec![Uid {
                    id: "second-body-uid".to_owned(),
                    atype: Some(3),
                    ext: None,
                }],
            ),
        ]);
        let partners = vec![
            make_partner("first.example.com"),
            make_partner("second.example.com"),
        ];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: Some(&eids_cookie),
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert!(
            stored.ids.is_empty(),
            "should persist neither the auction body nor the cookie EIDs"
        );
    }

    /// Runs a returning navigation's finalize against a live record and
    /// returns the `SharedID` it stores under `pubcid.org`.
    async fn stored_sharedid_after_navigation(
        consent: ConsentContext,
        sharedid: &SharedIdRequest,
        client_eids: Vec<Eid>,
    ) -> Option<String> {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("shrdid");
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(&consent, None, NOW_SECS, &settings.publisher.domain);
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row");
        let mut ec_context = EcContext::new_for_test_with_cookie(
            Some(ec_id.clone()),
            Some(ec_id.clone()),
            true,
            false,
            consent,
        );
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        ec_context.set_client_eids(client_eids);
        let registry = PartnerRegistry::from_config(&[make_partner("pubcid.org")])
            .expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid,
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        stored.ids.get("pubcid.org").map(|id| id.uid.clone())
    }

    fn sharedid_body_eid(id: &str) -> Eid {
        Eid::new(
            "pubcid.org",
            vec![Uid {
                id: id.to_owned(),
                atype: Some(1),
                ext: None,
            }],
        )
    }

    const STORED_SHAREDID: &str = "11111111-2222-4333-8444-555555555555";
    const OTHER_SHAREDID: &str = "66666666-7777-4888-9999-aaaaaaaaaaaa";

    fn pubcid_request(cookies: &str) -> SharedIdRequest {
        let req = http::Request::builder()
            .uri("https://example.com/")
            .header(http::header::COOKIE, cookies)
            .body(())
            .expect("should build request");
        SharedIdRequest::for_write_back(
            &SharedIdStorage::Cookie {
                name: "_pubcid".to_owned(),
                expires_days: None,
            },
            &req,
        )
    }

    fn pubcid_set_cookies(response: &Response<EdgeBody>) -> Vec<String> {
        response
            .headers()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter(|value| value.starts_with("_pubcid"))
            .map(str::to_owned)
            .collect()
    }

    /// One `SharedID` write-back case: what the record holds, the request and
    /// whether it is a navigation.
    struct WriteBackCase<'a> {
        consent: ConsentContext,
        stored: Option<&'a str>,
        sharedid: SharedIdRequest,
        navigation: bool,
        lookups: LookupResults,
    }

    /// Runs a returning reader's finalize and returns the `_pubcid` cookies
    /// the response sets and the `SharedID` the record holds afterwards.
    async fn run_write_back(case: WriteBackCase<'_>) -> (Vec<String>, Option<String>) {
        let (cookies, stored, _) = run_write_back_outcome(case, false).await;
        (cookies, stored)
    }

    /// As [`run_write_back`], also returning the `SharedID` the response
    /// leaves the reader with (what the EC route reports). With `preload`,
    /// the record is read before finalize, as the EC route does.
    async fn run_write_back_outcome(
        case: WriteBackCase<'_>,
        preload: bool,
    ) -> (Vec<String>, Option<String>, Option<String>) {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("wrback");
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        if let Some(stored) = case.stored {
            live.ids
                .insert("pubcid.org".to_owned(), KvPartnerId::single(stored));
        }
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row");
        let mut ec_context = EcContext::new_for_test_with_cookie(
            Some(ec_id.clone()),
            Some(ec_id.clone()),
            true,
            false,
            case.consent,
        );
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        if case.navigation {
            ec_context.set_navigation_permit(NavigationPermit::for_test());
        }
        ec_context.set_lookup_results(case.lookups);
        if preload {
            ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        }
        let registry = PartnerRegistry::from_config(&[make_partner("pubcid.org")])
            .expect("should build registry")
            .with_stored_owner("sharedid", &["pubcid.org"], None);
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &case.sharedid,
                now: NOW,
            },
            &mut response,
        )
        .await;

        let stored = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .and_then(|(entry, _)| entry.ids.get("pubcid.org").map(|id| id.uid.clone()));
        (
            pubcid_set_cookies(&response),
            stored,
            ec_context.kept_sharedid().map(str::to_owned),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kept_sharedid_follows_the_opt_out_and_purpose_four() {
        let cases = [
            (
                navigation_case(Some(STORED_SHAREDID), "other=1"),
                Some(STORED_SHAREDID),
                "a SharedID the response sets",
            ),
            (
                navigation_case(Some(STORED_SHAREDID), &format!("_pubcid={STORED_SHAREDID}")),
                Some(STORED_SHAREDID),
                "a SharedID the browser already holds",
            ),
            (
                WriteBackCase {
                    consent: purpose_one_only_consent(),
                    ..navigation_case(Some(STORED_SHAREDID), &format!("_pubcid={OTHER_SHAREDID}"))
                },
                None,
                "Purpose 4 denied (SID-6)",
            ),
            (
                navigation_case(
                    Some(STORED_SHAREDID),
                    &format!("_pubcid={STORED_SHAREDID}; _pubcid_optout=1"),
                ),
                None,
                "_pubcid_optout (SID-2)",
            ),
        ];

        for (case, expected, label) in cases {
            let (_, _, kept) = run_write_back_outcome(case, true).await;
            assert_eq!(
                kept.as_deref(),
                expected,
                "should report the kept SharedID for {label}"
            );
        }
        // WB-3: a record without SharedID gets one created on this navigation.
        let (_, stored, kept) =
            run_write_back_outcome(navigation_case(None, "other=1"), true).await;
        assert!(stored.is_some(), "should create a SharedID");
        assert_eq!(
            kept, stored,
            "should report the SharedID created on this navigation"
        );
    }

    fn navigation_case<'a>(stored: Option<&'a str>, cookies: &str) -> WriteBackCase<'a> {
        WriteBackCase {
            consent: granting_consent(),
            stored,
            sharedid: pubcid_request(cookies),
            navigation: true,
            lookups: LookupResults::default(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_generated_by_the_provider_is_written_back_in_the_same_navigation() {
        let generated = KvUid::new(
            UidValue::try_from(STORED_SHAREDID).expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("sharedid")),
            Expiry::Never,
        );
        let lookups = LookupResults::new(
            &sample_ec_id("wrback"),
            vec![ProviderLookup {
                provider: ProviderId::new("sharedid"),
                status: LookupStatus::Found {
                    kept: 1,
                    dropped: DropCounts::default(),
                },
                retry: RetryAction::Clear,
                entries: vec![(
                    SourceDomain::try_from("pubcid.org").expect("should build source"),
                    vec![KvEid::new(EidFields::default(), vec![generated])],
                )],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        );

        let (cookies, _) = run_write_back(WriteBackCase {
            lookups,
            ..navigation_case(None, "other=1")
        })
        .await;

        assert!(
            cookies
                .first()
                .is_some_and(|cookie| cookie.starts_with(&format!("_pubcid={STORED_SHAREDID};"))),
            "should set the SharedID the provider generated in this navigation's write: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_record_present_and_cookie_absent_sets_id_before_cmp_reports() {
        let settings = create_test_settings();
        let domain = settings.publisher.ec_cookie_domain();

        let (cookies, _) = run_write_back(navigation_case(Some(STORED_SHAREDID), "other=1")).await;

        assert_eq!(
            cookies.len(),
            1,
            "should defer the companion until the CMP reports: {cookies:?}"
        );
        assert_eq!(
            cookies[0],
            format!(
                "_pubcid={STORED_SHAREDID}; Domain={domain}; Path=/; Secure; SameSite=Lax; Max-Age=31536000"
            ),
            "should set the stored SharedID, readable by Prebid, for a year"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_unchanged_returning_reader_gets_no_set_cookie() {
        let (cookies, _) = run_write_back(navigation_case(
            Some(STORED_SHAREDID),
            &format!("_pubcid={STORED_SHAREDID}; _pubcid_cst=znv0HA%3D%3D"),
        ))
        .await;

        assert!(
            cookies.is_empty(),
            "should set no cookie for unchanged cookies: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_equal_cookie_without_a_companion_waits_for_the_cmp() {
        let (cookies, _) = run_write_back(navigation_case(
            Some(STORED_SHAREDID),
            &format!("_pubcid={STORED_SHAREDID}"),
        ))
        .await;

        assert!(
            cookies.is_empty(),
            "should defer the ambiguous first write: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_stored_value_wins_over_a_different_cookie() {
        let (cookies, stored) = run_write_back(navigation_case(
            Some(STORED_SHAREDID),
            &format!("_pubcid={OTHER_SHAREDID}"),
        ))
        .await;

        assert_eq!(
            stored.as_deref(),
            Some(STORED_SHAREDID),
            "should keep the stored SharedID"
        );
        assert!(
            cookies[0].starts_with(&format!("_pubcid={STORED_SHAREDID};")),
            "should restore the stored value in the cookie: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_opt_out_expires_both_cookies() {
        let (cookies, _) = run_write_back(navigation_case(
            Some(STORED_SHAREDID),
            &format!("_pubcid={STORED_SHAREDID}; _pubcid_optout=1"),
        ))
        .await;

        assert_eq!(cookies.len(), 2, "should expire both cookies: {cookies:?}");
        assert!(
            cookies.iter().all(|cookie| cookie.ends_with("Max-Age=0")),
            "should expire both cookies: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_denied_ec_consent_expires_both_cookies() {
        let denied = ConsentContext {
            jurisdiction: Jurisdiction::Gdpr,
            gdpr_applies: true,
            ..ConsentContext::default()
        };

        let (cookies, _) = run_write_back(WriteBackCase {
            consent: denied,
            ..navigation_case(Some(STORED_SHAREDID), &format!("_pubcid={STORED_SHAREDID}"))
        })
        .await;

        assert_eq!(cookies.len(), 2, "should expire both cookies: {cookies:?}");
        assert!(
            cookies.iter().all(|cookie| cookie.ends_with("Max-Age=0")),
            "should expire both cookies: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_purpose_four_denied_leaves_the_cookie_alone() {
        for cookies in ["other=1".to_owned(), format!("_pubcid={OTHER_SHAREDID}")] {
            let (set, _) = run_write_back(WriteBackCase {
                consent: purpose_one_only_consent(),
                ..navigation_case(Some(STORED_SHAREDID), &cookies)
            })
            .await;

            assert!(
                set.is_empty(),
                "Purpose 4 denied should set no SharedID cookie for `{cookies}`: {set:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_is_not_written_on_a_subresource_response() {
        let (cookies, _) = run_write_back(WriteBackCase {
            navigation: false,
            ..navigation_case(Some(STORED_SHAREDID), "other=1")
        })
        .await;

        assert!(
            cookies.is_empty(),
            "should not write back without a navigation"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_is_not_written_without_cookie_storage() {
        let req = http::Request::builder()
            .uri("https://example.com/")
            .header(http::header::COOKIE, "other=1")
            .body(())
            .expect("should build request");

        let (cookies, _) = run_write_back(WriteBackCase {
            sharedid: SharedIdRequest::for_write_back(&SharedIdStorage::LocalStorageOnly, &req),
            ..navigation_case(Some(STORED_SHAREDID), "other=1")
        })
        .await;

        assert!(
            cookies.is_empty(),
            "should not write a cookie Prebid keeps in local storage"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_is_created_stored_and_set_on_a_consented_first_visit() {
        let (cookies, stored) = run_write_back(navigation_case(None, "other=1")).await;

        let created = stored.expect("should store a created SharedID");
        assert!(
            uuid::Uuid::parse_str(&created).is_ok_and(|id| id.get_version_num() == 4),
            "should create a UUID v4 as Prebid writes: {created}"
        );
        assert!(
            cookies
                .first()
                .is_some_and(|cookie| cookie.starts_with(&format!("_pubcid={created};"))),
            "should set the created SharedID: {cookies:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sharedid_is_not_created_without_consent_storage_or_with_an_opt_out() {
        let html5_request = || {
            let req = http::Request::builder()
                .uri("https://example.com/")
                .header(http::header::COOKIE, "other=1")
                .body(())
                .expect("should build request");
            SharedIdRequest::for_write_back(&SharedIdStorage::LocalStorageOnly, &req)
        };
        let cases = [
            (
                "opt-out",
                WriteBackCase {
                    sharedid: pubcid_request("_pubcid_optout=1"),
                    ..navigation_case(None, "other=1")
                },
            ),
            (
                "Purpose 4 denied",
                WriteBackCase {
                    consent: purpose_one_only_consent(),
                    ..navigation_case(None, "other=1")
                },
            ),
            (
                "local storage only",
                WriteBackCase {
                    sharedid: html5_request(),
                    ..navigation_case(None, "other=1")
                },
            ),
            (
                "subresource",
                WriteBackCase {
                    navigation: false,
                    ..navigation_case(None, "other=1")
                },
            ),
        ];

        for (label, case) in cases {
            let (cookies, stored) = run_write_back(case).await;

            assert_eq!(stored, None, "should create no SharedID with {label}");
            assert!(
                cookies.iter().all(|cookie| cookie.ends_with("Max-Age=0")),
                "should set no SharedID with {label}: {cookies:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_stores_the_sharedid_cookie_under_pubcid() {
        let stored = stored_sharedid_after_navigation(
            granting_consent(),
            &SharedIdRequest::with_value_for_test("cookie-shared"),
            Vec::new(),
        )
        .await;

        assert_eq!(
            stored.as_deref(),
            Some("cookie-shared"),
            "should store the SharedID cookie under pubcid.org"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_stores_no_sharedid_for_an_opted_out_reader() {
        let stored = stored_sharedid_after_navigation(
            granting_consent(),
            &SharedIdRequest::opted_out_for_test("cookie-shared"),
            vec![sharedid_body_eid("body-shared")],
        )
        .await;

        assert_eq!(
            stored, None,
            "should store no SharedID from the cookie or the request EIDs after an opt-out"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_stores_no_sharedid_when_purpose_four_is_denied() {
        let stored = stored_sharedid_after_navigation(
            purpose_one_only_consent(),
            &SharedIdRequest::with_value_for_test("cookie-shared"),
            vec![sharedid_body_eid("body-shared")],
        )
        .await;

        assert_eq!(
            stored, None,
            "should store no SharedID with Purpose 1 granted and Purpose 4 denied"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withholds_eid_kv_writes_when_purpose_four_is_denied() {
        // A GDPR user can grant TCF Purpose 1 (storage/EC) while denying
        // Purpose 4 (personalized ads). `gate_eids_by_consent` already strips
        // EIDs from the outbound /auction bid request in that case; the KV
        // write path must apply the same Purpose 4 check, or a user's opt-out
        // is silently ignored for what gets persisted to the identity graph.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("purp4x");
        let graph = KvIdentityGraph::in_memory("test_store");
        let purpose1_only_consent = purpose_one_only_consent();
        let live = KvEntry::new(
            &purpose1_only_consent,
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row this request updates");
        let mut ec_context = EcContext::new_for_test_with_cookie(
            Some(ec_id.clone()),
            Some(ec_id.clone()),
            true,
            false,
            purpose1_only_consent,
        );
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        ec_context.set_client_eids(vec![Eid::new(
            "id5-sync.com".to_owned(),
            vec![Uid {
                id: "ID5_should_not_persist".to_owned(),
                atype: Some(1),
                ext: None,
            }],
        )]);
        let partners = vec![make_partner("id5-sync.com")];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert!(
            !stored.ids.contains_key("id5-sync.com"),
            "denying TCF Purpose 4 must keep the EID out of KV even though Purpose 1 \
             (EC) consent is granted"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withholds_provider_owned_fallback_when_purpose_four_is_denied() {
        // Arrange
        let settings = create_test_settings();
        let ec_id = sample_ec_id("purp4o");
        let graph = KvIdentityGraph::in_memory("test_store");
        let purpose1_only_consent = purpose_one_only_consent();
        let live = KvEntry::new(
            &purpose1_only_consent,
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row this request updates");
        let mut ec_context = EcContext::new_for_test_with_cookie(
            Some(ec_id.clone()),
            Some(ec_id.clone()),
            true,
            false,
            purpose1_only_consent,
        );
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        ec_context.set_client_eids(vec![Eid::new(
            "id5-sync.com".to_owned(),
            vec![Uid {
                id: "ID5_should_not_persist".to_owned(),
                atype: Some(1),
                ext: None,
            }],
        )]);
        let mut registry = PartnerRegistry::from_config(&[make_partner("id5-sync.com")])
            .expect("should build registry");
        assert!(
            registry.mark_provider_owned(
                "id5-sync.com",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                None
            ),
            "should mark the provider source"
        );
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        // Assert
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should keep the row");
        assert!(
            !stored.ids.contains_key("id5-sync.com"),
            "should keep the provider-owned fallback out of KV without Purpose 4"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_skips_browser_uid_for_provider_owned_source() {
        // Arrange
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint a new EC");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let mut registry = PartnerRegistry::from_config(&[make_partner("sharedid.org")])
            .expect("should build registry");
        assert!(
            registry.mark_provider_owned(
                "sharedid.org",
                crate::ec::eid_types::ProviderId::new("example-provider"),
                None
            ),
            "should mark the provider source"
        );
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::with_value_for_test("fallback-cookie-id"),
                now: NOW,
            },
            &mut response,
        )
        .await;

        // Assert
        let (stored, _) = graph
            .get(&ec_id)
            .await
            .expect("should read store")
            .expect("should create the row");
        assert!(
            !stored.ids.contains_key("sharedid.org"),
            "should not store a browser UID for a provider-owned source"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_auction_confirmed_miss_does_not_create_a_row() {
        // The same path with a genuinely absent row must stay a no-op: a route
        // without orphan recovery must never mint an identity-graph entry.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("named2");
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut ec_context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Missing {
                ec_id: ec_id.clone(),
            },
            false,
        );
        ec_context.set_eid_sync_source(EidSyncSource::Auction);
        let partners = vec![make_partner("sharedid.org")];
        let registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::with_value_for_test("shared-cookie-id"),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &ec_id, &response);
        assert!(
            graph
                .get(&ec_id)
                .await
                .expect("should read store")
                .is_none(),
            "a confirmed miss must not create a root entry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_transient_missing_row_confirms_present_and_does_not_rotate() {
        // The origin-overlapped preload transiently read `Missing` on an
        // eventually-consistent store, but the row actually exists. The
        // confirming re-read at finalize must adopt the live row instead of
        // rotating a valid identity (transient Add -> Missing -> Present).
        let settings = create_test_settings();
        let orphan = sample_ec_id("trans1");
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&orphan, &live)
            .await
            .expect("should seed the live row the preload missed");
        let mut ec_context = returning_user_context(
            &orphan,
            EcKvSnapshot::Missing {
                ec_id: orphan.clone(),
            },
            true,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
        assert!(
            matches!(ec_context.kv_snapshot(), EcKvSnapshot::Present { .. }),
            "confirming read must adopt the now-visible row rather than rotating"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_two_missing_reads_do_not_rotate_a_row_the_store_still_lists() {
        // Both the origin-overlapped preload and the confirming re-read missed,
        // but the row is live — the point reads were stale. Two stale reads are
        // not an absence proof, so the identity graph must be left intact and
        // recovery retried on a later navigation rather than fragmented behind
        // a replacement ID.
        let settings = create_test_settings();
        let orphan = sample_ec_id("stale1");
        // One stale read: the preload miss is the `Missing` snapshot below, and
        // this makes the confirming re-read miss too.
        let graph = KvIdentityGraph::stale_lookup("test_store", 1);
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&orphan, &live)
            .await
            .expect("should seed the live row both point reads miss");
        let mut ec_context = returning_user_context(
            &orphan,
            EcKvSnapshot::Missing {
                ec_id: orphan.clone(),
            },
            true,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
        assert_eq!(
            graph
                .get(&orphan)
                .await
                .expect("should read store")
                .map(|(entry, _)| entry.consent.ok),
            Some(true),
            "the original identity row must survive two stale point reads"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_rotates_when_only_a_longer_key_shares_the_orphan_prefix() {
        // `key_exists_confirmed` gates orphan recovery as well as withdrawal.
        // It matches whole keys, so a neighbouring key that merely starts with
        // the orphaned ID cannot answer for it. Under the prefix count this
        // path used before, that neighbour reported the orphan as still held
        // and suppressed a rotation the visitor needed — the same collision
        // this PR closes on the withdrawal path.
        let settings = create_test_settings();
        let orphan = sample_ec_id("prefix");
        let neighbour = format!("{orphan}-longer");
        let graph = KvIdentityGraph::in_memory("test_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&neighbour, &live)
            .await
            .expect("should seed the neighbouring row");
        assert!(
            !graph
                .key_exists_confirmed(&orphan)
                .await
                .expect("should confirm against the store"),
            "a longer key sharing the prefix must not prove the orphan exists"
        );
        let mut ec_context = returning_user_context(
            &orphan,
            EcKvSnapshot::Missing {
                ec_id: orphan.clone(),
            },
            true,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let replacement = ec_context.ec_value().expect("should rotate the orphan");
        assert_ne!(
            replacement, orphan,
            "a proven-absent orphan must rotate even with a prefix neighbour present"
        );
        assert!(
            graph
                .get(replacement)
                .await
                .expect("should read the replacement")
                .is_some(),
            "the replacement cookie should have a backing row"
        );
        assert!(
            graph
                .get(&neighbour)
                .await
                .expect("should read the neighbour")
                .is_some(),
            "the neighbouring identity must be left untouched"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_does_not_rotate_when_the_existence_check_fails() {
        // Absence is unprovable when the list itself errors. Rotation abandons a
        // year-lived identity, so it must not run on an unproven miss.
        let settings = create_test_settings();
        let orphan = sample_ec_id("nolist");
        let graph = KvIdentityGraph::unprovable_absence("test_store");
        let mut ec_context = returning_user_context(
            &orphan,
            EcKvSnapshot::Missing {
                ec_id: orphan.clone(),
            },
            true,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_generated_ec_does_not_emit_cookie_for_authoritative_missing_row() {
        let settings = create_test_settings();
        let generated_ec = sample_ec_id("genmis");
        let mut ec_context = make_context(
            Some(&generated_ec),
            None,
            false,
            true,
            Jurisdiction::NonRegulated,
        );
        ec_context.set_kv_snapshot(EcKvSnapshot::Missing {
            ec_id: generated_ec,
        });
        let graph = KvIdentityGraph::in_memory("test_store");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            !ec_cookie_emitted(&response),
            "must not emit a cookie without an authoritative backing row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_denied_without_cookie_is_noop() {
        let settings = create_test_settings();
        let mut ec_context = make_context(None, None, false, false, Jurisdiction::Unknown);
        let mut response = empty_response();

        let test_registry = PartnerRegistry::empty();
        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &test_registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "should not set EC header"
        );
        assert!(
            get_header(&response, "set-cookie").is_none(),
            "should not mutate cookie when there is nothing to revoke"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_unknown_jurisdiction_strips_headers_without_expiring_cookie() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("unk001");
        let mut ec_context = make_context(
            Some(&ec_id),
            Some(&ec_id),
            true,
            false,
            Jurisdiction::Unknown,
        );
        let mut response = empty_response();
        set_header(&mut response, "x-ts-ec", &ec_id);
        set_header(&mut response, "x-ts-eids", "[]");

        let test_registry = PartnerRegistry::empty();
        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &test_registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "should strip EC header when consent cannot be verified"
        );
        assert!(
            get_header(&response, "x-ts-eids").is_none(),
            "should strip EID header when consent cannot be verified"
        );
        assert!(
            get_header(&response, "set-cookie").is_none(),
            "should not expire the cookie without an explicit withdrawal signal"
        );
    }

    // -----------------------------------------------------------------------
    // Orphan-recovery gating and two-ID withdrawal
    // -----------------------------------------------------------------------

    fn mirror_cookies(response: &Response<EdgeBody>) -> Vec<String> {
        response
            .headers()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter(|cookie| cookie.starts_with("__Host-ts-eids-mirror="))
            .map(str::to_owned)
            .collect()
    }

    fn provider_found(source: &str) -> LookupResults {
        provider_found_by(source, "example-provider")
    }

    fn provider_found_by(source: &str, owner: &str) -> LookupResults {
        let uid = KvUid::new(
            UidValue::try_from("provider-uid").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new(owner)),
            Expiry::Never,
        );
        // Made for the EC ID `run_mirror_navigation` seeds.
        LookupResults::new(
            &sample_ec_id("mirr01"),
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Found {
                    kept: 1,
                    dropped: DropCounts::default(),
                },
                retry: RetryAction::Clear,
                entries: vec![(
                    SourceDomain::try_from(source).expect("should build source"),
                    vec![KvEid::new(EidFields::default(), vec![uid])],
                )],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        )
    }

    async fn run_mirror_navigation(
        lookups: LookupResults,
        mirror: Option<&str>,
        kv_read_failed: bool,
    ) -> Response<EdgeBody> {
        run_mirror_request(lookups, mirror, kv_read_failed, true).await
    }

    /// Runs a mirror navigation at request time `now`, returning the response
    /// and the mirror decision finalize reports.
    async fn run_mirror_navigation_at(
        lookups: LookupResults,
        mirror: Option<&str>,
        now: Option<UnixSeconds>,
    ) -> (Response<EdgeBody>, Option<MirrorCookie>) {
        run_mirror_request_at(lookups, mirror, false, true, MirrorGate::Open, now).await
    }

    async fn run_mirror_request(
        lookups: LookupResults,
        mirror: Option<&str>,
        kv_read_failed: bool,
        navigation: bool,
    ) -> Response<EdgeBody> {
        run_mirror_request_with_owner(
            lookups,
            mirror,
            kv_read_failed,
            navigation,
            MirrorGate::Open,
        )
        .await
    }

    /// What withholds the mirrored source in [`run_mirror_request_with_owner`].
    #[derive(Clone, Copy)]
    enum MirrorGate {
        /// Nothing withholds the source.
        Open,
        /// The source's owning provider has TCF vendor 9999 and the request's
        /// TCF string keeps Purposes 1 and 4 but denies that vendor.
        VendorDenied,
        /// A provider excludes the source where GDPR applies, and the request
        /// is a GDPR visit granting Purposes 1 and 4.
        RegionExcluded,
        /// The source's provider's cookies on this request record an opt-out.
        CookieOptedOut,
    }

    /// Runs a mirror request with the source withheld as `gate` says, with a
    /// request time only on a navigation, as production reads it.
    async fn run_mirror_request_with_owner(
        lookups: LookupResults,
        mirror: Option<&str>,
        kv_read_failed: bool,
        navigation: bool,
        gate: MirrorGate,
    ) -> Response<EdgeBody> {
        let now = if navigation { NOW } else { None };
        run_mirror_request_at(lookups, mirror, kv_read_failed, navigation, gate, now)
            .await
            .0
    }

    /// Runs a mirror request at request time `now` with the source withheld
    /// as `gate` says, returning the response and the mirror decision.
    async fn run_mirror_request_at(
        lookups: LookupResults,
        mirror: Option<&str>,
        kv_read_failed: bool,
        navigation: bool,
        gate: MirrorGate,
        now: Option<UnixSeconds>,
    ) -> (Response<EdgeBody>, Option<MirrorCookie>) {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("mirr01");
        let graph = KvIdentityGraph::in_memory("mirror_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row");
        let snapshot = if kv_read_failed {
            EcKvSnapshot::Failed {
                ec_id: ec_id.clone(),
            }
        } else {
            graph.load_snapshot(&ec_id).await
        };
        let mut ec_context = returning_user_context(&ec_id, snapshot, navigation);
        ec_context.set_mirror_cookie_for_test(mirror);
        ec_context.set_lookup_results(lookups);
        let owner_vendor = match gate {
            MirrorGate::Open | MirrorGate::RegionExcluded => None,
            MirrorGate::VendorDenied => NonZeroU16::new(9999),
            MirrorGate::CookieOptedOut => {
                ec_context.set_cookie_opted_out_sources(vec!["ids.example.com".to_owned()]);
                None
            }
        };
        if matches!(gate, MirrorGate::VendorDenied | MirrorGate::RegionExcluded) {
            *ec_context.consent_mut() = consent_granting_vendors(Vec::new());
        }
        // `example-provider` owns `ids.example.com`. `pull.example.com` runs
        // pull sync, so the registry configures its generated
        // `pull-sync:pull.example.com` owner as it does in production.
        // Startup rejects a provider source that a pull-sync partner also
        // claims, so the two stay on separate partners.
        let mut partner = make_partner("ids.example.com");
        partner.mirror_enabled = true;
        let mut pull_partner = make_partner("pull.example.com");
        pull_partner.mirror_enabled = true;
        pull_partner.pull_sync_enabled = true;
        pull_partner.pull_sync_url = Some("https://sync.example.com/pull".to_owned());
        pull_partner.pull_sync_allowed_domains = vec!["sync.example.com".to_owned()];
        pull_partner.ts_pull_token = Some(Redacted::new(
            "example-pull-token-32-bytes-minimum".to_owned(),
        ));
        let mut ec = settings.ec.clone();
        ec.partners = vec![partner, pull_partner];
        ec.identity_providers = vec![
            serde_json::from_value(serde_json::json!({
                "id": "example-provider",
                "kind": "example",
                "sources": ["ids.example.com"],
                "tcf_vendor_id": owner_vendor
            }))
            .expect("should parse the provider"),
        ];
        let mut registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        if matches!(gate, MirrorGate::RegionExcluded) {
            assert!(
                registry.exclude_where_gdpr_applies("ids.example.com"),
                "should exclude the source"
            );
        }
        let mut response = empty_response();

        let decision = ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now,
            },
            &mut response,
        )
        .await;
        (response, decision)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_sets_mirror_from_committed_row() {
        let response = run_mirror_navigation(provider_found("ids.example.com"), None, false).await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should set one mirror cookie");
        assert!(
            !cookies[0].contains("Max-Age=0") && cookies[0].contains("Max-Age="),
            "should set the mirror with a non-zero Max-Age"
        );
        assert!(
            !cookies[0].contains("HttpOnly") && !cookies[0].contains("Domain="),
            "should be JS-readable and host-only"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pull_sync_result_is_mirrored_with_its_owner() {
        let response = run_mirror_navigation(
            provider_found_by("pull.example.com", "pull-sync:pull.example.com"),
            None,
            false,
        )
        .await;

        let cookies = mirror_cookies(&response);
        assert_eq!(
            cookies.len(),
            1,
            "should mirror a provider-owned pull-sync UID"
        );
        assert_eq!(
            mirror_sources(mirror_value(&cookies[0])),
            Some(vec!["pull.example.com".to_owned()]),
            "should mirror the UID under the pull-sync partner's source"
        );
    }

    fn carried_mirror_for(sources: &[&str]) -> String {
        let eids: Vec<_> = sources
            .iter()
            .map(|source| {
                serde_json::json!({
                    "source": source,
                    "uids":[{"id":"11111111-1111-4111-8111-111111111111","atype":1,"exp":u64::MAX}]
                })
            })
            .collect();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({"v":1,"eids":eids}))
                .expect("should encode the carried mirror"),
        )
    }

    fn remembered_mirror_fixture() -> (EcContext, PartnerRegistry) {
        remembered_mirror_fixture_with_delivery(true, true, true)
    }

    fn remembered_mirror_fixture_with_delivery(
        bidstream: bool,
        mirror: bool,
        owner_enabled: bool,
    ) -> (EcContext, PartnerRegistry) {
        let mut ec = create_test_settings().ec;
        ec.partners = ["pubcid.org", "sharedid.org", "other.example.com"]
            .map(|source| {
                let mut partner = make_partner(source);
                partner.bidstream_enabled = bidstream;
                partner.mirror_enabled = mirror;
                partner
            })
            .to_vec();
        ec.identity_providers = vec![
            serde_json::from_value(serde_json::json!({
                "id":"sharedid", "kind":"test", "sources":["pubcid.org"], "enabled":owner_enabled
            }))
            .expect("should configure owner"),
        ];
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry");
        let ec_id = sample_ec_id("memrow");
        let mut row = KvEntry::tombstone(1000);
        row.consent.ok = true;
        row.opt_outs.insert(ProviderId::new("sharedid"), 2000);
        let mut context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Present {
                ec_id: ec_id.clone(),
                entry: Box::new(row),
                generation: None,
            },
            false,
        );
        context.set_mirror_cookie_for_test(Some(&carried_mirror_for(&["pubcid.org"])));
        (context, registry)
    }

    #[tokio::test]
    async fn finalizer_expires_remembered_carried_mirror_after_delivery_is_disabled() {
        // mirror=true without bidstream is rejected by registry startup validation.
        for (bidstream, mirror) in [(true, true), (true, false), (false, false)] {
            for active in [true, false] {
                let (mut context, registry) =
                    remembered_mirror_fixture_with_delivery(bidstream, mirror, true);
                let ec_id = context
                    .ec_value()
                    .expect("should retain identity")
                    .to_owned();
                let mut snapshot = context.kv_snapshot().clone();
                if let EcKvSnapshot::Present { entry, .. } = &mut snapshot {
                    entry.opt_outs.insert(
                        ProviderId::new("sharedid"),
                        if active { u64::MAX } else { 1 },
                    );
                }
                context.set_kv_snapshot(snapshot.clone());
                let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let graph =
                    KvIdentityGraph::counting("delivery-toggle", std::sync::Arc::clone(&reads));
                graph
                    .create(
                        &ec_id,
                        snapshot
                            .entry_for(&ec_id)
                            .expect("should hold matching row"),
                    )
                    .await
                    .expect("should seed existing graph state");
                let mut response = empty_response();
                ec_finalize_response(
                    &create_test_settings(),
                    &mut context,
                    Some(&graph),
                    &registry,
                    &FinalizeRequest {
                        eids_cookie: None,
                        sharedid: &SharedIdRequest::default(),
                        now: None,
                    },
                    &mut response,
                )
                .await;
                let cookies = mirror_cookies(&response);
                assert_eq!(
                    cookies.len(),
                    usize::from(active),
                    "should expire carried mirror for active owner independent of delivery: bidstream={bidstream}, mirror={mirror}"
                );
                assert!(
                    cookies.iter().all(|cookie| cookie.contains("Max-Age=0")),
                    "should never positively rewrite a nonnavigation mirror"
                );
                assert_eq!(
                    reads.load(std::sync::atomic::Ordering::Relaxed),
                    0,
                    "should reuse the already-known row after delivery changes"
                );
                assert_eq!(
                    context.kv_snapshot(),
                    &snapshot,
                    "should leave identity state unchanged after expiry"
                );
            }
        }
    }

    #[tokio::test]
    async fn navigation_without_time_expires_only_a_relevant_remembered_mirror() {
        for (bidstream, mirror) in [(true, true), (true, false), (false, false)] {
            for case in [
                "relevant memory",
                "past memory cannot be judged",
                "disabled owner",
                "unknown owner",
                "unrelated mirror",
                "mismatched row",
                "no memory",
                "no mirror",
            ] {
                let (mut context, registry) = remembered_mirror_fixture_with_delivery(
                    bidstream,
                    mirror,
                    case != "disabled owner",
                );
                context.set_navigation_permit(NavigationPermit::for_test());
                let mut snapshot = context.kv_snapshot().clone();
                if let EcKvSnapshot::Present { ec_id, entry, .. } = &mut snapshot {
                    match case {
                        "past memory cannot be judged" => {
                            entry.opt_outs.insert(ProviderId::new("sharedid"), 1);
                        }
                        "unknown owner" | "no memory" => {
                            entry.opt_outs.clear();
                            if case == "unknown owner" {
                                entry.opt_outs.insert(ProviderId::new("unknown"), 2000);
                            }
                        }
                        "mismatched row" => *ec_id = sample_ec_id("other1"),
                        _ => {}
                    }
                }
                context.set_kv_snapshot(snapshot.clone());
                if case == "unrelated mirror" {
                    context.set_mirror_cookie_for_test(Some(&carried_mirror_for(&[
                        "other.example.com",
                    ])));
                } else if case == "no mirror" {
                    context.set_mirror_cookie_for_test(None);
                }
                let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let graph = KvIdentityGraph::counting(
                    "navigation-clock-policy",
                    std::sync::Arc::clone(&reads),
                );
                let mut response = empty_response();
                ec_finalize_response(
                    &create_test_settings(),
                    &mut context,
                    Some(&graph),
                    &registry,
                    &FinalizeRequest {
                        eids_cookie: None,
                        sharedid: &SharedIdRequest::default(),
                        now: None,
                    },
                    &mut response,
                )
                .await;
                let should_expire =
                    matches!(case, "relevant memory" | "past memory cannot be judged");
                let cookies = mirror_cookies(&response);
                assert_eq!(
                    cookies.len(),
                    usize::from(should_expire),
                    "should expire only relevant navigation memory without time: {case}, delivery={bidstream}/{mirror}"
                );
                assert!(
                    cookies.iter().all(|cookie| cookie.contains("Max-Age=0")),
                    "should never positively rewrite a navigation mirror without time"
                );
                assert_eq!(
                    reads.load(std::sync::atomic::Ordering::Relaxed),
                    0,
                    "should not load another row for navigation clock failure: {case}"
                );
                assert_eq!(
                    context.kv_snapshot(),
                    &snapshot,
                    "should not change the known row without navigation time: {case}"
                );
                assert!(
                    !ec_cookie_emitted(&response),
                    "should not issue or refresh the EC without navigation time"
                );
            }
        }
    }

    #[tokio::test]
    async fn navigation_with_time_uses_the_remembered_mirror_deadline_exactly() {
        for (now, should_expire) in [(1000, true), (2000, false), (2001, false)] {
            let (mut context, registry) = remembered_mirror_fixture();
            context.set_navigation_permit(NavigationPermit::for_test());
            let mut snapshot = context.kv_snapshot().clone();
            if let EcKvSnapshot::Present { entry, .. } = &mut snapshot {
                let uid = KvUid::new(
                    UidValue::try_from("11111111-1111-4111-8111-111111111111")
                        .expect("should build valid SharedID"),
                    AgentType::try_from(1).expect("should build agent type"),
                    None,
                    Some(ProviderId::new("sharedid")),
                    Expiry::Never,
                );
                entry.ids.insert(
                    "pubcid.org".to_owned(),
                    KvPartnerId::from_eids(
                        vec![KvEid::new(EidFields::default(), vec![uid])],
                        UnixSeconds::new(1000),
                    )
                    .expect("should build live provider-written record"),
                );
            }
            context.set_kv_snapshot(snapshot);
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let graph = KvIdentityGraph::counting(
                "navigation-clock-deadline",
                std::sync::Arc::clone(&reads),
            );
            let mut response = empty_response();
            ec_finalize_response(
                &create_test_settings(),
                &mut context,
                Some(&graph),
                &registry,
                &FinalizeRequest {
                    eids_cookie: None,
                    sharedid: &SharedIdRequest::default(),
                    now: Some(UnixSeconds::new(now)),
                },
                &mut response,
            )
            .await;
            let cookies = mirror_cookies(&response);
            assert_eq!(
                cookies.len(),
                1,
                "should decide the carried mirror at {now}"
            );
            assert_eq!(
                cookies[0].contains("Max-Age=0"),
                should_expire,
                "should expire only strictly before the remembered deadline at {now}"
            );
            if !should_expire {
                let sources = mirror_sources(mirror_value(&cookies[0]))
                    .expect("should emit a valid provider mirror after memory expires");
                assert!(
                    sources.iter().any(|source| source == "pubcid.org"),
                    "should preserve positive provider delivery at deadline equality or later"
                );
            }
            assert_eq!(
                reads.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "should reuse the matching row with supplied navigation time"
            );
        }
    }

    #[test]
    fn remembered_mirror_clock_follows_ownership_after_delivery_changes() {
        for (bidstream, mirror) in [(true, true), (true, false), (false, false)] {
            for (clock, expected) in [
                (Some(1000), true),
                (Some(2000), false),
                (Some(2001), false),
                (None, true),
            ] {
                let (context, registry) =
                    remembered_mirror_fixture_with_delivery(bidstream, mirror, true);
                let calls = Cell::new(0);
                assert_eq!(
                    mirror_provider_policy_denied_with_clock(
                        &context,
                        &registry,
                        false,
                        None,
                        || {
                            calls.set(calls.get() + 1);
                            clock.map(UnixSeconds::new)
                        }
                    ),
                    expected,
                    "should use owner memory after delivery changes at {clock:?}"
                );
                assert_eq!(
                    calls.get(),
                    1,
                    "should check time exactly once for relevant owner memory"
                );
            }
            for case in ["disabled owner", "unrelated mirror", "mismatched row"] {
                let (mut context, registry) = remembered_mirror_fixture_with_delivery(
                    bidstream,
                    mirror,
                    case != "disabled owner",
                );
                if case == "unrelated mirror" {
                    context.set_mirror_cookie_for_test(Some(&carried_mirror_for(&[
                        "other.example.com",
                    ])));
                } else if case == "mismatched row" {
                    let mut snapshot = context.kv_snapshot().clone();
                    if let EcKvSnapshot::Present { ec_id, .. } = &mut snapshot {
                        *ec_id = sample_ec_id("other1");
                    }
                    context.set_kv_snapshot(snapshot);
                }
                let calls = Cell::new(0);
                assert!(
                    !mirror_provider_policy_denied_with_clock(
                        &context,
                        &registry,
                        false,
                        None,
                        || {
                            calls.set(calls.get() + 1);
                            None
                        }
                    ),
                    "should preserve {case} after delivery changes"
                );
                assert_eq!(calls.get(), 0, "should read no clock for {case}");
            }
        }
    }

    #[test]
    fn remembered_mirror_clock_is_lazy_and_navigation_failure_is_not_retried() {
        for (label, navigation, supplied, checked, expected, calls) in [
            (
                "active supplied time",
                false,
                Some(1000),
                Some(1000),
                true,
                0,
            ),
            ("expiry equality", false, Some(2000), Some(1000), false, 0),
            (
                "expired supplied time",
                false,
                Some(2001),
                Some(1000),
                false,
                0,
            ),
            ("active checked time", false, None, Some(1000), true, 1),
            ("checked equality", false, None, Some(2000), false, 1),
            ("checked time failure", false, None, None, true, 1),
            ("navigation time failure", true, None, Some(1000), true, 0),
        ] {
            let (context, registry) = remembered_mirror_fixture();
            let count = Cell::new(0);
            let denied = mirror_provider_policy_denied_with_clock(
                &context,
                &registry,
                navigation,
                supplied.map(UnixSeconds::new),
                || {
                    count.set(count.get() + 1);
                    checked.map(UnixSeconds::new)
                },
            );
            assert_eq!(
                denied, expected,
                "should apply remembered mirror policy for {label}"
            );
            assert_eq!(
                count.get(),
                calls,
                "should read checked time only when needed for {label}"
            );
        }
    }

    #[test]
    fn irrelevant_mirror_policy_does_not_read_the_clock() {
        for case in [
            "no mirror",
            "unrelated mirror",
            "not read",
            "missing",
            "failed",
            "mismatched",
            "unknown owner",
            "disabled owner",
            "no memory",
        ] {
            let (mut context, mut registry) = remembered_mirror_fixture();
            let ec_id = context.ec_value().expect("should have EC").to_owned();
            match case {
                "no mirror" => context.set_mirror_cookie_for_test(None),
                "unrelated mirror" => context
                    .set_mirror_cookie_for_test(Some(&carried_mirror_for(&["other.example.com"]))),
                "not read" => context.set_kv_snapshot(EcKvSnapshot::NotRead),
                "missing" => context.set_kv_snapshot(EcKvSnapshot::Missing { ec_id }),
                "failed" => context.set_kv_snapshot(EcKvSnapshot::Failed { ec_id }),
                "mismatched" => {
                    let mut snapshot = context.kv_snapshot().clone();
                    if let EcKvSnapshot::Present { ec_id, .. } = &mut snapshot {
                        *ec_id = sample_ec_id("other1");
                    }
                    context.set_kv_snapshot(snapshot);
                }
                "unknown owner" | "no memory" => {
                    let mut snapshot = context.kv_snapshot().clone();
                    if let EcKvSnapshot::Present { entry, .. } = &mut snapshot {
                        entry.opt_outs.clear();
                        if case == "unknown owner" {
                            entry.opt_outs.insert(ProviderId::new("unknown"), u64::MAX);
                        }
                    }
                    context.set_kv_snapshot(snapshot);
                }
                "disabled owner" => {
                    let mut ec = create_test_settings().ec;
                    ec.partners = ["pubcid.org", "sharedid.org"]
                        .map(|source| {
                            let mut partner = make_partner(source);
                            partner.mirror_enabled = true;
                            partner
                        })
                        .to_vec();
                    ec.identity_providers = vec![serde_json::from_value(serde_json::json!({"id":"sharedid","kind":"test","sources":["pubcid.org"],"enabled":false})).expect("should configure disabled owner")];
                    registry = PartnerRegistry::from_ec_with_kinds(&ec, |_| true)
                        .expect("should build disabled registry");
                }
                _ => unreachable!("should use a listed case"),
            }
            for navigation in [false, true] {
                let count = Cell::new(0);
                assert!(
                    !mirror_provider_policy_denied_with_clock(
                        &context,
                        &registry,
                        navigation,
                        None,
                        || {
                            count.set(count.get() + 1);
                            None
                        }
                    ),
                    "should preserve the carried value for {case}, navigation={navigation}"
                );
                assert_eq!(count.get(), 0, "should not read time for {case}");
            }
        }
    }

    #[test]
    fn remembered_mirror_policy_covers_both_sharedid_alias_directions() {
        for owner_source in ["pubcid.org", "sharedid.org"] {
            for mirror_source in ["pubcid.org", "sharedid.org", "PUBCID.ORG.", "SHAREDID.ORG."] {
                let (mut context, _) = remembered_mirror_fixture();
                let mut ec = create_test_settings().ec;
                ec.partners = ["pubcid.org", "sharedid.org"]
                    .map(|source| {
                        let mut partner = make_partner(source);
                        partner.mirror_enabled = true;
                        partner
                    })
                    .to_vec();
                ec.identity_providers = vec![
                    serde_json::from_value(
                        serde_json::json!({"id":"sharedid","kind":"test","sources":[owner_source]}),
                    )
                    .expect("should configure alias owner"),
                ];
                let registry = PartnerRegistry::from_ec_with_kinds(&ec, |_| true)
                    .expect("should build registry");
                context.set_mirror_cookie_for_test(Some(&carried_mirror_for(&[mirror_source])));
                assert!(
                    mirror_provider_policy_denied_with_clock(
                        &context,
                        &registry,
                        false,
                        None,
                        || Some(UnixSeconds::new(1000))
                    ),
                    "should expire {mirror_source} for active owner of {owner_source}"
                );
            }
        }
    }

    #[tokio::test]
    async fn finalizer_expires_carried_sharedid_for_remembered_owner_opt_out() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![make_partner("pubcid.org")];
        settings.ec.identity_providers = vec![
            serde_json::from_value(
                serde_json::json!({"id":"sharedid","kind":"test","sources":["pubcid.org"]}),
            )
            .expect("should configure owner"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
            .expect("should build registry");
        let ec_id = sample_ec_id("carmem");
        let mut row = KvEntry::tombstone(NOW_SECS);
        row.consent.ok = true;
        row.opt_outs.insert(ProviderId::new("sharedid"), u64::MAX);
        let graph = KvIdentityGraph::in_memory("carried-sharedid");
        graph
            .create(&ec_id, &row)
            .await
            .expect("should seed remembered row");
        let mut context = returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, true);
        let request = http::Request::builder()
            .header(
                "cookie",
                "_pubcid=11111111-1111-4111-8111-111111111111; _pubcid_cst=old; unrelated=keep",
            )
            .body(())
            .expect("should build carried cookies");
        let sharedid = SharedIdRequest::for_write_back(
            &SharedIdStorage::Cookie {
                name: "_pubcid".to_owned(),
                expires_days: None,
            },
            &request,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &sharedid,
                now: NOW,
            },
            &mut response,
        )
        .await;

        let cookies: Vec<_> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.starts_with("_pubcid=;") && cookie.contains("Max-Age=0")),
            "should expire the carried managed UID under remembered opt-out"
        );
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.starts_with("_pubcid_cst=;") && cookie.contains("Max-Age=0")),
            "should expire its carried companion without refreshing it"
        );
        assert!(
            cookies
                .iter()
                .all(|cookie| !cookie.starts_with("unrelated=")),
            "should not mutate unrelated publisher cookies"
        );
        assert!(
            context
                .kv_snapshot()
                .entry_for(&ec_id)
                .expect("should retain matching row")
                .opted_out(&ProviderId::new("sharedid"), UnixSeconds::new(NOW_SECS)),
            "should preserve active memory rather than delete the row"
        );
    }

    #[tokio::test]
    async fn finalizer_does_not_retry_failed_time_for_managed_cookie_policy() {
        let mut settings = create_test_settings();
        settings.ec.partners = vec![make_partner("pubcid.org")];
        settings.ec.identity_providers = vec![
            serde_json::from_value(
                serde_json::json!({"id":"sharedid","kind":"test","sources":["pubcid.org"]}),
            )
            .expect("should configure owner"),
        ];
        let registry = PartnerRegistry::from_ec_with_kinds(&settings.ec, |_| true)
            .expect("should build registry");
        let ec_id = sample_ec_id("carmem");
        let mut row = KvEntry::tombstone(NOW_SECS);
        row.consent.ok = true;
        row.opt_outs.insert(ProviderId::new("sharedid"), 1);
        let graph = KvIdentityGraph::in_memory("carried-sharedid");
        graph
            .create(&ec_id, &row)
            .await
            .expect("should seed remembered row");
        let mut context = returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, true);
        let request = http::Request::builder()
            .header(
                "cookie",
                "_pubcid=11111111-1111-4111-8111-111111111111; _pubcid_cst=old; unrelated=keep",
            )
            .body(())
            .expect("should build carried cookies");
        let sharedid = SharedIdRequest::for_write_back(
            &SharedIdStorage::Cookie {
                name: "_pubcid".to_owned(),
                expires_days: None,
            },
            &request,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &sharedid,
                now: None,
            },
            &mut response,
        )
        .await;

        let cookies: Vec<_> = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.starts_with("_pubcid=;") && cookie.contains("Max-Age=0")),
            "should expire the carried managed UID under remembered opt-out"
        );
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.starts_with("_pubcid_cst=;") && cookie.contains("Max-Age=0")),
            "should expire its carried companion without refreshing it"
        );
        assert!(
            cookies
                .iter()
                .all(|cookie| !cookie.starts_with("unrelated=")),
            "should not mutate unrelated publisher cookies"
        );
        assert_eq!(
            cookies.len(),
            2,
            "should emit only the configured managed-cookie expiry pair"
        );
        assert!(
            cookies.iter().all(|cookie| cookie.contains("Max-Age=0")),
            "should never append a positive identity cookie after navigation time failed"
        );
        assert_eq!(
            context
                .kv_snapshot()
                .entry_for(&ec_id)
                .expect("should retain matching row")
                .opt_outs
                .get(&ProviderId::new("sharedid")),
            Some(&1),
            "should leave remembered state unchanged when navigation time failed"
        );
    }

    #[test]
    fn remembered_opt_out_expires_a_carried_mirror_without_navigation_time() {
        let mut ec = create_test_settings().ec;
        let mut partner = make_partner("ids.example.com");
        partner.mirror_enabled = true;
        ec.partners = vec![partner];
        ec.identity_providers = vec![
            serde_json::from_value(serde_json::json!({
                "id":"example-provider", "kind":"test", "sources":["ids.example.com"]
            }))
            .expect("should configure the enabled owner"),
        ];
        let registry =
            PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build the registry");
        let ec_id = sample_ec_id("optout");
        let mut entry = KvEntry::tombstone(NOW_SECS);
        entry.consent.ok = true;
        entry
            .opt_outs
            .insert(ProviderId::new("example-provider"), u64::MAX);
        let mut context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Present {
                ec_id: ec_id.clone(),
                entry: Box::new(entry),
                generation: None,
            },
            false,
        );
        let mirror = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({"v":1,"eids":[{
                "source":"ids.example.com", "uids":[{"id":"11111111-1111-4111-8111-111111111111","atype":1,"exp":u64::MAX}]
            }]})).expect("should encode the old carried mirror")
        );
        context.set_mirror_cookie_for_test(Some(&mirror));
        let mut response = empty_response();

        apply_mirror(&context, &registry, false, None, &mut response);

        assert_eq!(
            mirror_cookies(&response),
            [format!(
                "{COOKIE_TS_EIDS_MIRROR}=; Path=/; Secure; SameSite=Lax; Max-Age=0"
            )],
            "should expire only the carried mirror from the known remembered opt-out"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vendor_withdrawal_expires_the_mirror_on_a_non_navigation() {
        let response = run_mirror_request_with_owner(
            provider_found("ids.example.com"),
            Some("stale"),
            false,
            false,
            MirrorGate::VendorDenied,
        )
        .await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire a mirror whose owning vendor lost consent"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vendor_withdrawal_expires_the_mirror_when_the_row_is_unavailable() {
        let response = run_mirror_request_with_owner(
            provider_found("ids.example.com"),
            Some("stale"),
            true,
            true,
            MirrorGate::VendorDenied,
        )
        .await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire the mirror without a readable row"
        );
    }

    /// Runs a mirror request with two mirrored partners: `a.example.com`,
    /// whose owning vendor 1111 is granted, and `b.example.com`, whose owning
    /// vendor 9999 is denied. The lookup finds UIDs for both.
    async fn run_split_vendor_mirror_request(
        mirror: Option<&str>,
        navigation: bool,
    ) -> Response<EdgeBody> {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("mirr01");
        let graph = KvIdentityGraph::in_memory("mirror_store");
        let live = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the live row");
        let mut ec_context =
            returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, navigation);
        *ec_context.consent_mut() = consent_granting_vendors(vec![1111]);
        ec_context.set_mirror_cookie_for_test(mirror);
        let entry = |source: &str| {
            let uid = KvUid::new(
                UidValue::try_from("provider-uid").expect("should build uid"),
                AgentType::try_from(1).expect("should build atype"),
                None,
                Some(ProviderId::new("example-provider")),
                Expiry::Never,
            );
            (
                SourceDomain::try_from(source).expect("should build source"),
                vec![KvEid::new(EidFields::default(), vec![uid])],
            )
        };
        ec_context.set_lookup_results(LookupResults::new(
            &ec_id,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Found {
                    kept: 2,
                    dropped: DropCounts::default(),
                },
                retry: RetryAction::Clear,
                entries: vec![entry("a.example.com"), entry("b.example.com")],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        ));
        let partners = ["a.example.com", "b.example.com"].map(|source| {
            let mut partner = make_partner(source);
            partner.mirror_enabled = true;
            partner
        });
        let mut registry = PartnerRegistry::from_config(&partners).expect("should build registry");
        registry.mark_provider_owned(
            "a.example.com",
            crate::ec::eid_types::ProviderId::new("example-provider"),
            NonZeroU16::new(1111),
        );
        registry.mark_provider_owned(
            "b.example.com",
            crate::ec::eid_types::ProviderId::new("example-provider"),
            NonZeroU16::new(9999),
        );
        let registry = registry
            .with_stored_owner("example-provider", &["a.example.com"], Some(1111))
            .with_stored_owner("example-provider", &["b.example.com"], Some(9999));
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: if navigation { NOW } else { None },
            },
            &mut response,
        )
        .await;
        response
    }

    fn mirror_value(cookie: &str) -> &str {
        cookie
            .strip_prefix("__Host-ts-eids-mirror=")
            .and_then(|rest| rest.split(';').next())
            .expect("should carry a mirror value")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn partial_vendor_denial_keeps_a_mirror_without_the_denied_vendor() {
        // Arrange
        let navigation = run_split_vendor_mirror_request(None, true).await;
        let set = mirror_cookies(&navigation);
        assert_eq!(set.len(), 1, "should set the mirror on navigation");
        let value = mirror_value(&set[0]).to_owned();
        let sources = mirror_sources(&value).expect("should decode the mirror");
        assert_eq!(
            sources,
            vec!["a.example.com".to_owned()],
            "should mirror only the granted vendor's partner"
        );

        // Act
        let non_navigation = run_split_vendor_mirror_request(Some(&value), false).await;
        let next_navigation = run_split_vendor_mirror_request(Some(&value), true).await;

        // Assert
        assert!(
            mirror_cookies(&non_navigation).is_empty(),
            "should keep a mirror that holds no denied vendor's UIDs"
        );
        assert!(
            mirror_cookies(&next_navigation).is_empty(),
            "should not re-set an unchanged mirror on the next navigation"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_expiry_mirror_is_kept_until_its_exp_is_within_seven_days() {
        // Arrange: the first navigation sets `exp` to day 0 plus 30 days.
        const DAY: u64 = 86_400;
        let at = |seconds: u64| Some(UnixSeconds::new(MIRROR_DAY_START + seconds));
        let (first, _) =
            run_mirror_navigation_at(provider_found("ids.example.com"), None, at(60)).await;
        let set = mirror_cookies(&first);
        assert_eq!(
            set.len(),
            1,
            "should set the mirror on the first navigation"
        );
        let value = mirror_value(&set[0]).to_owned();
        let returning = |seconds: u64| {
            let value = value.clone();
            async move {
                run_mirror_navigation_at(
                    provider_found("ids.example.com"),
                    Some(&value),
                    at(seconds),
                )
                .await
            }
        };

        // Act
        let (same_day, _) = returning(DAY - 1).await;
        let (next_day, next_day_decision) = returning(DAY + 60).await;
        let (day_22, _) = returning(22 * DAY + 60).await;
        let (day_23, _) = returning(23 * DAY + 60).await;

        // Assert
        for (response, when) in [
            (&same_day, "later the same UTC day"),
            (&next_day, "on the next UTC day"),
            (&day_22, "while its exp is more than 7 days away"),
        ] {
            assert!(
                mirror_cookies(response).is_empty(),
                "should keep an unchanged mirror {when}"
            );
        }
        match next_day_decision {
            Some(MirrorCookie::Set(kept)) => assert_eq!(
                kept.as_str(),
                value,
                "should report the kept mirror, so the EC route answers with it"
            ),
            other => panic!("should decide to keep the mirror, got {other:?}"),
        }
        let refreshed = mirror_cookies(&day_23);
        assert_eq!(
            refreshed.len(),
            1,
            "should re-set the mirror once its exp is within 7 days"
        );
        assert_ne!(
            mirror_value(&refreshed[0]),
            value,
            "should carry the current exp"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn partial_vendor_denial_expires_a_mirror_holding_the_denied_vendor() {
        // Arrange
        let json = serde_json::json!({
            "v": 1,
            "eids": [
                {"source": "a.example.com", "uids": [{"id": "provider-uid", "atype": 1}]},
                {"source": "b.example.com", "uids": [{"id": "provider-uid", "atype": 1}]},
            ],
        });
        let value = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.to_string());

        // Act
        let response = run_split_vendor_mirror_request(Some(&value), false).await;

        // Assert
        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire a mirror holding a denied vendor's UIDs"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn region_exclusion_expires_the_mirror_on_a_non_navigation() {
        let response = run_mirror_request_with_owner(
            provider_found("ids.example.com"),
            Some("stale"),
            false,
            false,
            MirrorGate::RegionExcluded,
        )
        .await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire a mirror holding a source excluded where GDPR applies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cookie_opt_out_expires_the_mirror_on_a_non_navigation() {
        let response = run_mirror_request_with_owner(
            provider_found("ids.example.com"),
            Some("stale"),
            false,
            false,
            MirrorGate::CookieOptedOut,
        )
        .await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire a mirror holding a source opted out in provider cookies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn vendor_withdrawal_without_a_mirror_cookie_emits_nothing() {
        let response = run_mirror_request_with_owner(
            provider_found("ids.example.com"),
            None,
            false,
            false,
            MirrorGate::VendorDenied,
        )
        .await;

        assert!(
            mirror_cookies(&response).is_empty(),
            "should not expire a mirror the request did not carry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn consented_non_navigation_leaves_the_mirror_untouched() {
        let response = run_mirror_request(
            provider_found("ids.example.com"),
            Some("stale"),
            false,
            false,
        )
        .await;

        assert!(
            mirror_cookies(&response).is_empty(),
            "should neither set nor expire the mirror outside a navigation"
        );
    }

    /// A row holding an `example-provider` UID and an `old-provider` UID.
    fn removed_owner_row(settings: &Settings) -> KvEntry {
        let uid = |id: &str, owner: &str| {
            KvUid::new(
                UidValue::try_from(id).expect("should build uid"),
                AgentType::try_from(1).expect("should build atype"),
                None,
                Some(ProviderId::new(owner)),
                Expiry::At(UnixSeconds::new(NOW_SECS + 10 * 24 * 60 * 60)),
            )
        };
        let mut entry = KvEntry::new(
            &granting_consent(),
            None,
            NOW_SECS,
            &settings.publisher.domain,
        );
        entry.ids.insert(
            "ids.example.com".to_owned(),
            KvPartnerId::from_eids(
                vec![KvEid::new(
                    EidFields::default(),
                    vec![
                        uid("kept-uid", "example-provider"),
                        uid("removed-uid", "old-provider"),
                    ],
                )],
                UnixSeconds::new(NOW_SECS),
            )
            .expect("should keep the live UIDs"),
        );
        entry
    }

    /// The mirrored partner's registry, with disabled `old-provider` still
    /// configured or already removed.
    fn removed_owner_registry(old_provider_configured: bool) -> PartnerRegistry {
        let mut ec = create_test_settings().ec;
        let mut partner = make_partner("ids.example.com");
        partner.mirror_enabled = true;
        ec.partners = vec![partner];
        ec.identity_providers = vec![
            serde_json::from_value(serde_json::json!({
                "id": "example-provider",
                "kind": "example",
                "sources": ["ids.example.com"]
            }))
            .expect("should parse the enabled provider"),
        ];
        if old_provider_configured {
            ec.identity_providers.push(
                serde_json::from_value(serde_json::json!({
                    "id": "old-provider",
                    "kind": "example",
                    "enabled": false,
                    "sources": ["ids.example.com"]
                }))
                .expect("should parse the disabled provider"),
            );
        }
        PartnerRegistry::from_ec_with_kinds(&ec, |_| true).expect("should build registry")
    }

    /// Finalizes a request carrying the mirror `carried`, with a request
    /// time only on a navigation, as production reads it.
    async fn finalize_with_carried_mirror(
        graph: &KvIdentityGraph,
        ec_id: &str,
        registry: &PartnerRegistry,
        carried: &str,
        navigation: bool,
    ) -> (Response<EdgeBody>, Option<MirrorCookie>) {
        let settings = create_test_settings();
        let mut ec_context =
            returning_user_context(ec_id, graph.load_snapshot(ec_id).await, navigation);
        ec_context.set_mirror_cookie_for_test(Some(carried));
        let mut response = empty_response();
        let decision = ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(graph),
            registry,
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: if navigation { NOW } else { None },
            },
            &mut response,
        )
        .await;
        (response, decision)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn carried_mirror_keeps_a_removed_owners_uid_until_a_navigation_rebuilds_it() {
        // Arrange: a navigation mirrored both UIDs while `old-provider` was
        // configured, then the operator removed it. A carried mirror holds
        // no owners, so off a navigation nothing can tell that one of its
        // UIDs lost its owner. The graph applies no provider policy, so the
        // row still holds that UID and only the mirror's own per-UID check
        // can leave it out of the rebuilt value.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("mirr01");
        let graph = KvIdentityGraph::in_memory("mirror_store");
        let row = removed_owner_row(&settings);
        graph
            .create(&ec_id, &row)
            .await
            .expect("should seed the row");
        let MirrorCookie::Set(carried) = build_mirror(
            Some(&row),
            &returning_user_context(&ec_id, EcKvSnapshot::NotRead, true),
            &removed_owner_registry(true),
            UnixSeconds::new(NOW_SECS),
        ) else {
            panic!("should mirror both UIDs while both owners are configured");
        };
        let registry = removed_owner_registry(false);

        // Act
        let (subresource, untouched) =
            finalize_with_carried_mirror(&graph, &ec_id, &registry, carried.as_str(), false).await;
        let (navigation, rebuilt) =
            finalize_with_carried_mirror(&graph, &ec_id, &registry, carried.as_str(), true).await;

        // Assert
        let ids = |value: &MirrorValue| {
            let json: serde_json::Value =
                serde_json::from_str(value.json()).expect("should parse the mirror");
            json["eids"][0]["uids"]
                .as_array()
                .expect("should hold UIDs")
                .iter()
                .map(|uid| uid["id"].as_str().expect("should hold an id").to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&carried),
            vec!["kept-uid".to_owned(), "removed-uid".to_owned()],
            "should carry the removed owner's UID from before the removal"
        );
        assert!(
            untouched.is_none() && mirror_cookies(&subresource).is_empty(),
            "should leave the carried mirror untouched off a navigation"
        );
        let Some(MirrorCookie::Set(value)) = rebuilt else {
            panic!("should rebuild the mirror on the navigation");
        };
        assert_eq!(
            ids(&value),
            vec!["kept-uid".to_owned()],
            "should rebuild the mirror without the removed owner's UID"
        );
        assert_eq!(
            mirror_cookies(&navigation).len(),
            1,
            "should replace the carried mirror on the navigation"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_with_an_unchanged_mirror_emits_no_cookie() {
        // Arrange: every navigation runs at the fixed request time `NOW`, so
        // the mirror's `exp` cannot move between them.
        let first = run_mirror_navigation(provider_found("ids.example.com"), None, false).await;
        let set = mirror_cookies(&first);
        let value = mirror_value(&set[0]);

        // Act
        let (unchanged, decision) =
            run_mirror_navigation_at(provider_found("ids.example.com"), Some(value), NOW).await;
        let changed =
            run_mirror_navigation(provider_found("ids.example.com"), Some("stale"), false).await;

        // Assert
        assert!(
            mirror_cookies(&unchanged).is_empty(),
            "should not re-set a mirror whose value is unchanged"
        );
        assert!(
            matches!(&decision, Some(MirrorCookie::Set(kept)) if kept.as_str() == value),
            "should still report the unchanged mirror as the response's mirror"
        );
        assert_eq!(
            mirror_cookies(&changed).len(),
            1,
            "should set the mirror when its value changed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn clock_failure_leaves_the_mirror_untouched_on_a_navigation() {
        // Act
        let (fresh, fresh_decision) =
            run_mirror_navigation_at(provider_found("ids.example.com"), None, None).await;
        let (carried, carried_decision) =
            run_mirror_navigation_at(provider_found("ids.example.com"), Some("stale"), None).await;
        let (denied, denied_decision) = run_mirror_request_at(
            provider_found("ids.example.com"),
            Some("stale"),
            false,
            true,
            MirrorGate::VendorDenied,
            None,
        )
        .await;

        // Assert
        assert!(
            mirror_cookies(&fresh).is_empty() && fresh_decision.is_none(),
            "should not set the mirror without a clock"
        );
        assert!(
            mirror_cookies(&carried).is_empty() && carried_decision.is_none(),
            "should not re-set a carried mirror without a clock"
        );
        let denied_cookies = mirror_cookies(&denied);
        assert!(
            denied_cookies.len() == 1
                && denied_cookies[0].contains("Max-Age=0")
                && denied_decision == Some(MirrorCookie::Expire),
            "should still expire a mirror holding a denied vendor's UIDs without a clock"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn clock_failure_still_expires_the_mirror_for_a_missing_or_withdrawn_row() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("mirr01");
        let mut partner = make_partner("ids.example.com");
        partner.mirror_enabled = true;
        let registry = PartnerRegistry::from_config(&[partner]).expect("should build registry");
        for (label, snapshot) in [
            (
                "missing row",
                EcKvSnapshot::Missing {
                    ec_id: ec_id.clone(),
                },
            ),
            (
                "withdrawn row",
                EcKvSnapshot::Present {
                    ec_id: ec_id.clone(),
                    entry: Box::new(KvEntry::tombstone(NOW_SECS)),
                    generation: Some(1),
                },
            ),
        ] {
            // Arrange
            let graph = KvIdentityGraph::in_memory("mirror_store");
            let mut ec_context = returning_user_context(&ec_id, snapshot, true);
            ec_context.set_mirror_cookie_for_test(Some("stale"));
            ec_context.set_lookup_results(provider_found("ids.example.com"));
            let mut response = empty_response();

            // Act
            let decision = ec_finalize_response(
                &settings,
                &mut ec_context,
                Some(&graph),
                &registry,
                &FinalizeRequest {
                    eids_cookie: None,
                    sharedid: &SharedIdRequest::default(),
                    now: None,
                },
                &mut response,
            )
            .await;

            // Assert
            let cookies = mirror_cookies(&response);
            assert!(
                cookies.len() == 1
                    && cookies[0].contains("Max-Age=0")
                    && decision == Some(MirrorCookie::Expire),
                "{label}: should expire a carried mirror without a clock"
            );
            assert!(
                graph.get(&ec_id).await.expect("should read").is_none(),
                "{label}: should write no row without the request time"
            );
            assert_did_not_rotate(&ec_context, &ec_id, &response);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_without_provider_uids_expires_mirror() {
        let response = run_mirror_navigation(LookupResults::default(), Some("stale"), false).await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire the mirror when no provider UID qualifies"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_without_mirror_cookie_emits_no_expiry() {
        let response = run_mirror_navigation(LookupResults::default(), None, false).await;

        assert!(
            mirror_cookies(&response).is_empty(),
            "should not expire a mirror the request did not carry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kv_read_failure_leaves_mirror_untouched() {
        let response =
            run_mirror_navigation(provider_found("ids.example.com"), Some("stale"), true).await;

        assert!(
            mirror_cookies(&response).is_empty(),
            "should leave the mirror untouched when the row could not be read"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawn_consent_without_mirror_cookie_emits_nothing() {
        let settings = create_test_settings();
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context = make_context_with_consent(None, None, false, false, consent);
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            mirror_cookies(&response).is_empty(),
            "should not expire a mirror the request did not carry"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawn_consent_expires_mirror_on_any_response() {
        let settings = create_test_settings();
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context = make_context_with_consent(None, None, false, false, consent);
        ec_context.set_mirror_cookie_for_test(Some("stale"));
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let cookies = mirror_cookies(&response);
        assert_eq!(cookies.len(), 1, "should emit one mirror cookie");
        assert!(
            cookies[0].contains("Max-Age=0"),
            "should expire the mirror without a navigation"
        );
    }

    fn granting_consent() -> ConsentContext {
        ConsentContext {
            jurisdiction: Jurisdiction::NonRegulated,
            source: ConsentSource::Cookie,
            ..Default::default()
        }
    }

    fn returning_user_context(
        orphan: &str,
        snapshot: EcKvSnapshot,
        recovery_eligible: bool,
    ) -> EcContext {
        let mut ec = EcContext::new_for_test_with_ip(
            Some(orphan.to_owned()),
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec.set_recovery_eligible(recovery_eligible);
        if recovery_eligible {
            // Only a top-level navigation is recovery eligible, and only a
            // navigation carries the page-load write permit.
            ec.set_navigation_permit(NavigationPermit::for_test());
        }
        ec.set_kv_snapshot(snapshot);
        ec
    }

    /// Whether the response sets or expires the `ts-ec` cookie; other
    /// cookies, such as the mirror, are ignored.
    fn ec_cookie_emitted(response: &Response<EdgeBody>) -> bool {
        response
            .headers()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|cookie| cookie.starts_with("ts-ec="))
    }

    fn assert_did_not_rotate(ec_context: &EcContext, orphan: &str, response: &Response<EdgeBody>) {
        assert_eq!(
            ec_context.ec_value(),
            Some(orphan),
            "must not rotate the active EC ID"
        );
        assert!(!ec_context.ec_generated(), "must not mark a rotated EC");
        assert!(
            !ec_cookie_emitted(response),
            "must not emit a replacement cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_not_read_snapshot_does_not_rotate() {
        let settings = create_test_settings();
        let orphan = sample_ec_id("notrd1");
        let mut ec_context = returning_user_context(&orphan, EcKvSnapshot::NotRead, true);
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_failed_snapshot_does_not_rotate() {
        let settings = create_test_settings();
        let orphan = sample_ec_id("faild1");
        let mut ec_context = returning_user_context(
            &orphan,
            EcKvSnapshot::Failed {
                ec_id: orphan.clone(),
            },
            true,
        );
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_tombstone_snapshot_does_not_rotate() {
        let settings = create_test_settings();
        let orphan = sample_ec_id("tomb01");
        let tombstone = EcKvSnapshot::Present {
            ec_id: orphan.clone(),
            entry: Box::new(KvEntry::tombstone(NOW_SECS)),
            generation: Some(1),
        };
        let mut ec_context = returning_user_context(&orphan, tombstone, true);
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_subresource_missing_row_does_not_rotate() {
        let settings = create_test_settings();
        let orphan = sample_ec_id("subrs1");
        // Missing row, but the request is not a recovery-eligible browser navigation.
        let mut ec_context = returning_user_context(
            &orphan,
            EcKvSnapshot::Missing {
                ec_id: orphan.clone(),
            },
            false,
        );
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_did_not_rotate(&ec_context, &orphan, &response);
        assert!(
            graph
                .get(&orphan)
                .await
                .expect("should read store")
                .is_none(),
            "a non-eligible request must not create the missing root"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_tombstones_present_id_and_skips_missing_other() {
        let settings = create_test_settings();
        let active_ec = sample_ec_id("activ2");
        let cookie_ec = sample_ec_id("cook2e");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&active_ec), Some(&cookie_ec), true, false, consent);
        // Carry a snapshot only for the active ID; the other ID must be looked up
        // independently and never created if absent.
        let graph = KvIdentityGraph::in_memory("test_store");
        graph
            .create(&active_ec, &live_entry())
            .await
            .expect("should seed active row");
        ec_context.set_kv_snapshot(graph.load_snapshot(&active_ec).await);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (active_stored, _) = graph
            .get(&active_ec)
            .await
            .expect("should read active row")
            .expect("active row should remain as a tombstone");
        assert!(
            !active_stored.consent.ok,
            "the present active ID should be tombstoned after strong confirmation"
        );
        assert!(
            graph
                .get(&cookie_ec)
                .await
                .expect("should read store")
                .is_none(),
            "a missing second ID must never be created by withdrawal"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_tombstones_the_active_and_cookie_ids_once() {
        let settings = create_test_settings();
        let active_ec = sample_ec_id("activ3");
        let cookie_ec = sample_ec_id("cook3e");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&active_ec), Some(&cookie_ec), true, false, consent);
        let graph = KvIdentityGraph::in_memory("test_store");
        graph
            .create(
                &active_ec,
                &KvEntry::minimal("active.example.com", "active-uid", 1_000),
            )
            .await
            .expect("should seed active row");
        graph
            .create(
                &cookie_ec,
                &KvEntry::minimal("cookie.example.com", "cookie-uid", 1_000),
            )
            .await
            .expect("should seed cookie row");
        ec_context.set_kv_snapshot(graph.load_snapshot(&active_ec).await);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (active_tombstone, active_generation) = graph
            .get(&active_ec)
            .await
            .expect("should read active row")
            .expect("should retain active tombstone");
        let (cookie_tombstone, cookie_generation) = graph
            .get(&cookie_ec)
            .await
            .expect("should read cookie row")
            .expect("should retain cookie tombstone");
        assert!(
            !active_tombstone.consent.ok,
            "active row should be withdrawn"
        );
        assert!(
            active_tombstone.ids.is_empty(),
            "active IDs should be cleared"
        );
        assert!(
            !cookie_tombstone.consent.ok,
            "the cookie's row should be withdrawn too"
        );

        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut repeated_response = empty_response();
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut repeated_response,
        )
        .await;

        assert_eq!(
            graph
                .get(&active_ec)
                .await
                .expect("should read active row")
                .expect("should retain active tombstone")
                .1,
            active_generation,
            "repeated finalization should not rewrite active tombstone"
        );
        assert_eq!(
            graph
                .get(&cookie_ec)
                .await
                .expect("should read cookie row")
                .expect("should retain cookie tombstone")
                .1,
            cookie_generation,
            "repeated finalization should not rewrite the cookie tombstone"
        );
    }

    #[test]
    fn finalize_completes_under_futures_block_on() {
        // Fastly's `finalize_response` hook drives finalization with
        // `futures::executor::block_on`, which panics if an awaited step nests
        // a second blocking executor. Tokio tests tolerate that nesting.
        futures::executor::block_on(async {
            let settings = create_test_settings();

            let withdrawn = sample_ec_id("fxwd01");
            let consent = ConsentContext {
                jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                gpc: true,
                source: ConsentSource::Cookie,
                ..Default::default()
            };
            let mut ec_context =
                make_context_with_consent(Some(&withdrawn), Some(&withdrawn), true, false, consent);
            let graph = KvIdentityGraph::in_memory("test_store");
            graph
                .create(&withdrawn, &live_entry())
                .await
                .expect("should seed the withdrawn identity");
            ec_context.set_kv_snapshot(graph.load_snapshot(&withdrawn).await);
            let mut response = empty_response();
            ec_finalize_response(
                &settings,
                &mut ec_context,
                Some(&graph),
                &PartnerRegistry::empty(),
                &FinalizeRequest {
                    eids_cookie: None,
                    sharedid: &SharedIdRequest::default(),
                    now: NOW,
                },
                &mut response,
            )
            .await;
            let (entry, _) = graph
                .get(&withdrawn)
                .await
                .expect("should read the withdrawn row")
                .expect("should keep the withdrawn row");
            assert!(
                !entry.consent.ok,
                "should tombstone the withdrawn identity under a blocking executor"
            );

            let orphan = sample_ec_id("fxor01");
            let mut ec_context = returning_user_context(
                &orphan,
                EcKvSnapshot::Missing {
                    ec_id: orphan.clone(),
                },
                true,
            );
            let mut response = empty_response();
            ec_finalize_response(
                &settings,
                &mut ec_context,
                Some(&graph),
                &PartnerRegistry::empty(),
                &FinalizeRequest {
                    eids_cookie: None,
                    sharedid: &SharedIdRequest::default(),
                    now: NOW,
                },
                &mut response,
            )
            .await;
            assert_ne!(
                ec_context.ec_value(),
                Some(orphan.as_str()),
                "should rotate the orphaned identity under a blocking executor"
            );
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_keeps_the_active_snapshot_when_the_cookie_id_differs() {
        // Withdrawal IDs come from a HashSet, so visit order varies between
        // runs. Repeat with fresh sets so a snapshot overwritten by the
        // non-active cookie ID's outcome cannot pass by luck.
        for round in 0..16 {
            let settings = create_test_settings();
            let active_ec = sample_ec_id("activ9");
            let cookie_ec = sample_ec_id("cook9e");
            let consent = ConsentContext {
                jurisdiction: Jurisdiction::UsState("CA".to_owned()),
                gpc: true,
                source: ConsentSource::Cookie,
                ..Default::default()
            };
            let mut ec_context =
                make_context_with_consent(Some(&active_ec), Some(&cookie_ec), true, false, consent);
            let graph = KvIdentityGraph::in_memory("test_store");
            graph
                .create(&active_ec, &live_entry())
                .await
                .expect("should seed active row");
            graph
                .create(&cookie_ec, &live_entry())
                .await
                .expect("should seed cookie row");
            ec_context.set_kv_snapshot(graph.load_snapshot(&active_ec).await);
            let mut response = empty_response();

            ec_finalize_response(
                &settings,
                &mut ec_context,
                Some(&graph),
                &PartnerRegistry::empty(),
                &FinalizeRequest {
                    eids_cookie: None,
                    sharedid: &SharedIdRequest::default(),
                    now: NOW,
                },
                &mut response,
            )
            .await;

            assert!(
                ec_context.kv_snapshot().belongs_to(&active_ec),
                "round {round}: the context snapshot should stay on the active ID"
            );
            assert!(
                ec_context
                    .kv_snapshot()
                    .entry_for(&active_ec)
                    .is_some_and(|entry| !entry.consent.ok),
                "round {round}: the context snapshot should hold the active ID's tombstone"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withdrawal_keeps_cookie_deletion_on_kv_failure() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("failw1");
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context =
            make_context_with_consent(Some(&ec_id), Some(&ec_id), true, false, consent);
        ec_context.set_pull_marker_present_for_test(true);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let graph = KvIdentityGraph::failing("unavailable-store");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let cookies = response
            .headers()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>();
        assert_eq!(
            response.status(),
            200,
            "KV failure should not change response status"
        );
        assert!(
            cookies
                .iter()
                .any(|cookie| { cookie.starts_with("ts-ec=;") && cookie.contains("Max-Age=0") }),
            "KV failure should not prevent EC cookie deletion"
        );
        assert!(
            cookies.iter().any(|cookie| {
                cookie.starts_with("ts-ec-pull-complete=;") && cookie.contains("Max-Age=0")
            }),
            "KV failure should not prevent marker deletion"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_withdrawal_without_marker_or_ec_cookie_does_not_set_cookie() {
        let settings = create_test_settings();
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context = make_context_with_consent(None, None, false, false, consent);
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            response.headers().get(http::header::SET_COOKIE).is_none(),
            "withdrawal without browser identity state should not add a cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_withdrawal_expires_marker_without_ec_cookie() {
        let settings = create_test_settings();
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        let mut ec_context = make_context_with_consent(None, None, false, false, consent);
        ec_context.set_pull_marker_present_for_test(true);
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            None,
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let cookies = response
            .headers()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>();
        assert!(
            cookies.iter().any(|cookie| {
                cookie.starts_with("ts-ec-pull-complete=;") && cookie.contains("Max-Age=0")
            }),
            "withdrawal should expire the marker independently of EC cookie state"
        );
        assert!(
            cookies.iter().all(|cookie| !cookie.starts_with("ts-ec=;")),
            "missing EC cookie should not add an EC-cookie expiry"
        );
    }

    fn registry_for(source: &str) -> PartnerRegistry {
        PartnerRegistry::from_config(&[make_partner(source)]).expect("should build registry")
    }

    fn eids_cookie(source: &str, uid: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(
            serde_json::json!([{ "source": source, "uids": [{ "id": uid, "atype": 1 }] }])
                .to_string(),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auction_request_never_writes_cookie_eids() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("auc001");
        let graph = KvIdentityGraph::in_memory("finalize");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let mut ec_context = EcContext::new_for_test(Some(ec_id.clone()), granting_consent());
        ec_context.set_eid_sync_source(EidSyncSource::Auction);
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        let cookie = eids_cookie("partner.example.com", "u-1");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("partner.example.com"),
            &FinalizeRequest {
                eids_cookie: Some(&cookie),
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read")
            .expect("should exist");
        assert!(
            entry.ids.is_empty(),
            "should not write cookie EIDs from a non-navigation request"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn navigation_writes_browser_eids_once() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("nav001");
        let graph = KvIdentityGraph::in_memory("finalize");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let mut ec_context = EcContext::new_for_test(Some(ec_id.clone()), granting_consent());
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let cookie = eids_cookie("partner.example.com", "u-1");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("partner.example.com"),
            &FinalizeRequest {
                eids_cookie: Some(&cookie),
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read")
            .expect("should exist");
        assert_eq!(
            entry.ids["partner.example.com"].uid, "u-1",
            "should persist browser uid"
        );
        assert!(
            ec_context.take_navigation_permit().is_none(),
            "should spend the permit"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn redirect_navigation_does_not_write() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("red001");
        let graph = KvIdentityGraph::in_memory("finalize");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let mut ec_context = EcContext::new_for_test(Some(ec_id.clone()), granting_consent());
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let cookie = eids_cookie("partner.example.com", "u-1");
        let mut response = empty_response();
        *response.status_mut() = http::StatusCode::FOUND;

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("partner.example.com"),
            &FinalizeRequest {
                eids_cookie: Some(&cookie),
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read")
            .expect("should exist");
        assert!(entry.ids.is_empty(), "should not write on a redirect");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generated_ec_without_permit_gets_no_cookie_or_row() {
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint");
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            graph.get(&ec_id).await.expect("should read").is_none(),
            "should not create without a permit"
        );
        assert!(
            get_header(&response, "set-cookie").is_none(),
            "should not issue the EC"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generated_ec_with_permit_creates_row_and_sets_cookie() {
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            graph.get(&ec_id).await.expect("should read").is_some(),
            "should create the row"
        );
        assert!(
            get_header(&response, "set-cookie").is_some(),
            "should issue the EC"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generated_ec_without_a_clock_gets_no_cookie_or_row() {
        // Arrange
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: None,
            },
            &mut response,
        )
        .await;

        // Assert
        assert!(
            graph.get(&ec_id).await.expect("should read").is_none(),
            "should not write a row without the request time"
        );
        assert!(
            !ec_cookie_emitted(&response),
            "should not issue an EC without a row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generated_ec_gets_no_after_response_permit() {
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            graph.get(&ec_id).await.expect("should read").is_some(),
            "should create the row"
        );
        assert!(
            ec_context.take_after_response_permit().is_none(),
            "should not allow after-response lookups for an EC minted on this navigation"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generated_ec_collision_retries_with_a_fresh_id() {
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(&settings, Some(&graph))
            .await
            .expect("should mint");
        let colliding_id = ec_context.ec_value().expect("should mint").to_owned();
        graph
            .create(&colliding_id, &live_entry())
            .await
            .expect("should seed a colliding row");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let issued = ec_context.ec_value().expect("should keep an EC").to_owned();
        assert_ne!(issued, colliding_id, "should retry with a fresh EC ID");
        assert!(
            graph
                .get(&issued)
                .await
                .expect("should read the fresh row")
                .is_some(),
            "should create the fresh ID's row before issuing it"
        );
        assert!(
            get_header_str(&response, "set-cookie")
                .is_some_and(|cookie| cookie.starts_with(&format!("ts-ec={issued}"))),
            "should issue the fresh EC ID"
        );
    }

    /// [`EcKvStore`] wrapper whose first `collisions` `Add` writes report a
    /// precondition failure, forcing a create to retry with a fresh ID.
    struct AddCollidingEcKv {
        inner: InMemoryEcKv,
        collisions_remaining: Mutex<u32>,
        add_attempts: Mutex<u32>,
    }

    impl AddCollidingEcKv {
        fn new(collisions: u32) -> Self {
            Self {
                inner: InMemoryEcKv::new("add-colliding-store"),
                collisions_remaining: Mutex::new(collisions),
                add_attempts: Mutex::new(0),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl EcKvStore for Rc<AddCollidingEcKv> {
        fn store_name(&self) -> &str {
            self.inner.store_name()
        }
        async fn lookup(
            &self,
            key: &str,
        ) -> Result<Option<EcKvLookup>, Report<TrustedServerError>> {
            self.inner.lookup(key).await
        }
        async fn key_exists(&self, key: &str) -> Result<bool, Report<TrustedServerError>> {
            self.inner.key_exists(key).await
        }
        async fn insert(
            &self,
            key: &str,
            write: EcKvWrite<'_>,
        ) -> Result<EcKvWriteOutcome, Report<TrustedServerError>> {
            if matches!(write.mode, EcKvWriteMode::Add) {
                *self
                    .add_attempts
                    .lock()
                    .expect("should lock attempt counter") += 1;
                let mut remaining = self
                    .collisions_remaining
                    .lock()
                    .expect("should lock collision counter");
                if *remaining > 0 {
                    *remaining -= 1;
                    return Ok(EcKvWriteOutcome::PreconditionFailed);
                }
            }
            self.inner.insert(key, write).await
        }
        async fn list_keys_with_prefix(
            &self,
            prefix: &str,
            limit: u32,
        ) -> Result<Vec<String>, Report<TrustedServerError>> {
            self.inner.list_keys_with_prefix(prefix, limit).await
        }
        async fn delete(&self, key: &str) -> Result<(), Report<TrustedServerError>> {
            self.inner.delete(key).await
        }
    }

    fn colliding_graph(collisions: u32) -> (KvIdentityGraph, Rc<AddCollidingEcKv>) {
        let store = Rc::new(AddCollidingEcKv::new(collisions));
        (KvIdentityGraph::new(Rc::clone(&store)), store)
    }

    fn add_attempts(store: &AddCollidingEcKv) -> u32 {
        *store
            .add_attempts
            .lock()
            .expect("should lock attempt counter")
    }

    async fn finalize_minted_navigation(
        settings: &Settings,
        graph: &KvIdentityGraph,
        ip: &str,
    ) -> (EcContext, Response<EdgeBody>) {
        let mut ec_context =
            EcContext::new_for_test_with_ip(None, granting_consent(), Some(ip.to_owned()));
        ec_context
            .generate_if_needed(settings, Some(graph))
            .await
            .expect("should mint");
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();
        ec_finalize_response(
            settings,
            &mut ec_context,
            Some(graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;
        (ec_context, response)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_if_needed_retries_id_collision_then_persists() {
        let settings = create_test_settings();
        let (graph, store) = colliding_graph(2);

        let (ec, response) = finalize_minted_navigation(&settings, &graph, "192.0.2.5").await;

        assert!(ec.ec_value().is_some(), "should allocate a fresh EC ID");
        assert!(ec.ec_generated(), "should mark the EC as generated");
        assert!(
            matches!(ec.kv_snapshot(), EcKvSnapshot::Present { .. }),
            "generation should seed a present snapshot"
        );
        assert_eq!(
            add_attempts(&store),
            3,
            "should make one Add per collision plus the one that lands"
        );
        assert!(
            ec_cookie_emitted(&response),
            "should issue the EC once its row is persisted"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn generate_if_needed_errors_after_collision_exhaustion() {
        let settings = create_test_settings();
        // Collide on every attempt so the bounded retry is exhausted.
        let (graph, store) = colliding_graph(u32::MAX);

        let (_ec, response) = finalize_minted_navigation(&settings, &graph, "192.0.2.6").await;

        assert_eq!(
            add_attempts(&store),
            MAX_CREATE_ATTEMPTS,
            "should stop after the bounded number of attempts"
        );
        assert!(
            !ec_cookie_emitted(&response),
            "must not issue an EC ID it could not persist"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orphan_recovery_retries_id_collision_then_persists() {
        let settings = create_test_settings();
        let orphaned_ec = sample_ec_id("orphn2");
        let (graph, store) = colliding_graph(2);
        let mut ec_context = EcContext::new_for_test_with_ip(
            Some(orphaned_ec.clone()),
            granting_consent(),
            Some("192.0.2.11".to_owned()),
        );
        ec_context.set_recovery_eligible(true);
        ec_context.set_kv_snapshot(EcKvSnapshot::Missing {
            ec_id: orphaned_ec.clone(),
        });
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        let replacement = ec_context.ec_value().expect("should rotate orphan");
        assert_ne!(replacement, orphaned_ec, "should rotate to a fresh ID");
        assert!(
            graph
                .get(replacement)
                .await
                .expect("should read replacement")
                .is_some(),
            "replacement cookie should have a backing row"
        );
        assert_eq!(
            add_attempts(&store),
            3,
            "should make one Add per collision plus the one that lands"
        );
        assert!(
            ec_cookie_emitted(&response),
            "should emit replacement cookie after persistence"
        );
    }

    /// A minted EC with a page-phase lookup that found one UID.
    async fn minted_context_with_lookup(
        settings: &Settings,
        graph: &KvIdentityGraph,
    ) -> (EcContext, String) {
        let mut ec_context = EcContext::new_for_test_with_ip(
            None,
            granting_consent(),
            Some("192.0.2.10".to_owned()),
        );
        ec_context
            .generate_if_needed(settings, Some(graph))
            .await
            .expect("should mint");
        let ec_id = ec_context.ec_value().expect("should mint").to_owned();
        let uid = KvUid::new(
            UidValue::try_from("p-first-visit").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(ProviderId::new("example-provider")),
            Expiry::Never,
        );
        ec_context.set_lookup_results(LookupResults::new(
            &ec_id,
            vec![ProviderLookup {
                provider: ProviderId::new("example-provider"),
                status: LookupStatus::Found {
                    kept: 1,
                    dropped: DropCounts::default(),
                },
                retry: RetryAction::Clear,
                entries: vec![(
                    SourceDomain::try_from("provider.example.com").expect("should build source"),
                    vec![KvEid::new(EidFields::default(), vec![uid])],
                )],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        ));
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        (ec_context, ec_id)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn minted_ec_row_is_created_with_its_lookup_results() {
        // Arrange
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let (mut ec_context, ec_id) = minted_context_with_lookup(&settings, &graph).await;
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("provider.example.com"),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        // Assert
        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read row")
            .expect("should create row");
        assert!(
            entry.ids.contains_key("provider.example.com"),
            "should store the first navigation's lookup result in the created row"
        );
        assert!(
            get_header(&response, "set-cookie").is_some(),
            "should issue the minted EC"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn minted_ec_collision_retries_without_its_lookup_results() {
        // Arrange
        let settings = create_test_settings();
        let graph = KvIdentityGraph::in_memory("finalize");
        let (mut ec_context, ec_id) = minted_context_with_lookup(&settings, &graph).await;
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed a colliding row");
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("provider.example.com"),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        // Assert
        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read row")
            .expect("should keep the colliding row");
        assert!(
            !entry.ids.contains_key("provider.example.com"),
            "should not write lookup results into another visitor's row"
        );
        let issued = ec_context.ec_value().expect("should keep an EC").to_owned();
        assert_ne!(issued, ec_id, "should retry with a fresh EC ID");
        let (fresh, _) = graph
            .get(&issued)
            .await
            .expect("should read the fresh row")
            .expect("should create the fresh row");
        assert!(
            !fresh.ids.contains_key("provider.example.com"),
            "should not carry lookups made for the colliding ID into the fresh row"
        );
    }

    fn withdrawing_context(ec_id: &str) -> EcContext {
        let consent = ConsentContext {
            jurisdiction: Jurisdiction::UsState("CA".to_owned()),
            gpc: true,
            source: ConsentSource::Cookie,
            ..Default::default()
        };
        make_context_with_consent(Some(ec_id), Some(ec_id), true, false, consent)
    }

    async fn assert_withdrawn(graph: &KvIdentityGraph, ec_id: &str, response: &Response<EdgeBody>) {
        let (entry, _) = graph
            .get(ec_id)
            .await
            .expect("should read")
            .expect("should keep the tombstone");
        assert!(!entry.consent.ok, "should tombstone the row");
        assert!(
            get_header_str(response, "set-cookie")
                .is_some_and(|cookie| cookie.contains("Max-Age=0")),
            "should expire the EC cookie"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_without_permit_tombstones_row_and_expires_cookie() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("wd0001");
        let graph = KvIdentityGraph::in_memory("finalize");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let mut ec_context = withdrawing_context(&ec_id);
        let mut response = empty_response();
        set_header(&mut response, "x-ts-ec", "stale");

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_withdrawn(&graph, &ec_id, &response).await;
        assert!(
            get_header(&response, "x-ts-ec").is_none(),
            "should still strip EC response headers"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_on_a_redirect_tombstones_row_and_expires_cookie() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("wd0002");
        let graph = KvIdentityGraph::in_memory("finalize");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let mut ec_context = withdrawing_context(&ec_id);
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        ec_context.set_navigation_permit(NavigationPermit::for_test());
        let mut response = empty_response();
        *response.status_mut() = http::StatusCode::FOUND;

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_withdrawn(&graph, &ec_id, &response).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn withdrawal_retries_after_a_concurrent_write() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("wd0003");
        let graph = KvIdentityGraph::in_memory("finalize");
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let mut ec_context = withdrawing_context(&ec_id);
        ec_context.set_kv_snapshot(graph.load_snapshot(&ec_id).await);
        graph
            .upsert_partner_id(&ec_id, "partner.example.com", "late-uid")
            .await
            .expect("should write concurrently after the snapshot");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert_withdrawn(&graph, &ec_id, &response).await;
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withholds_after_response_lookups_when_the_confirmed_write_fails() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("after3");
        let graph = KvIdentityGraph::write_failing_with(
            &ec_id,
            &crate::ec::kv_types::KvEntry::minimal("p.example", "uid", 1),
        )
        .await;
        // The preload missed a row the confirmation read then finds, and the
        // navigation's write against it fails.
        let mut ec_context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Missing {
                ec_id: ec_id.clone(),
            },
            true,
        );
        ec_context.set_eid_sync_source(EidSyncSource::Navigation);
        let cookie = eids_cookie("partner.example.com", "u-1");
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("partner.example.com"),
            &FinalizeRequest {
                eids_cookie: Some(&cookie),
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            ec_context.take_after_response_permit().is_none(),
            "should not allow a follow-up write after the page-load write failed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_allows_after_response_lookups_on_a_live_row() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("after1");
        let graph = KvIdentityGraph::in_memory("test_store");
        graph
            .create(
                &ec_id,
                &crate::ec::kv_types::KvEntry::minimal("p.example", "uid", 1),
            )
            .await
            .expect("should seed the identity");
        let mut ec_context =
            returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, true);
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            ec_context.take_after_response_permit().is_some(),
            "should allow after-response lookups when the page write had nothing to change"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withholds_after_response_lookups_when_the_row_read_failed() {
        let settings = create_test_settings();
        let ec_id = sample_ec_id("after2");
        let graph = KvIdentityGraph::in_memory("test_store");
        let mut ec_context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Failed {
                ec_id: ec_id.clone(),
            },
            true,
        );
        let mut response = empty_response();

        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        assert!(
            ec_context.take_after_response_permit().is_none(),
            "should not allow after-response lookups when the page phase failed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_withholds_after_response_lookups_on_a_tombstoned_row() {
        // Arrange: a consented navigation reads a withdrawn row.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("after4");
        let graph = KvIdentityGraph::in_memory("test_store");
        graph
            .create(&ec_id, &KvEntry::tombstone(1000))
            .await
            .expect("should seed the tombstone");
        let mut ec_context =
            returning_user_context(&ec_id, graph.load_snapshot(&ec_id).await, true);
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &PartnerRegistry::empty(),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        // Assert
        assert!(
            ec_context.take_after_response_permit().is_none(),
            "should not allow after-response lookups for a withdrawn row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn finalize_adopted_row_keeps_a_concurrent_provider_opt_out() {
        // Arrange: the preload missed the row; meanwhile another request
        // recorded provider P's opt-out on it, and P's lookup found a UID.
        let settings = create_test_settings();
        let ec_id = sample_ec_id("optout");
        let graph = KvIdentityGraph::in_memory("test_store");
        let provider = ProviderId::new("example-provider");
        let mut live = live_entry();
        live.opt_outs.insert(provider.clone(), NOW_SECS + 86_400);
        graph
            .create(&ec_id, &live)
            .await
            .expect("should seed the row");
        let mut ec_context = returning_user_context(
            &ec_id,
            EcKvSnapshot::Missing {
                ec_id: ec_id.clone(),
            },
            true,
        );
        let uid = KvUid::new(
            UidValue::try_from("p-restored").expect("should build uid"),
            AgentType::try_from(1).expect("should build atype"),
            None,
            Some(provider.clone()),
            Expiry::Never,
        );
        ec_context.set_lookup_results(LookupResults::new(
            &ec_id,
            vec![ProviderLookup {
                provider,
                status: LookupStatus::Found {
                    kept: 1,
                    dropped: DropCounts::default(),
                },
                retry: RetryAction::Clear,
                entries: vec![(
                    SourceDomain::try_from("provider.example.com").expect("should build source"),
                    vec![KvEid::new(EidFields::default(), vec![uid])],
                )],
                cleared: Vec::new(),
                opt_out: OptOutMemory::Unchanged,
            }],
        ));
        let mut response = empty_response();

        // Act
        ec_finalize_response(
            &settings,
            &mut ec_context,
            Some(&graph),
            &registry_for("provider.example.com"),
            &FinalizeRequest {
                eids_cookie: None,
                sharedid: &SharedIdRequest::default(),
                now: NOW,
            },
            &mut response,
        )
        .await;

        // Assert
        let (entry, _) = graph
            .get(&ec_id)
            .await
            .expect("should read row")
            .expect("should keep row");
        assert!(
            !entry.ids.contains_key("provider.example.com"),
            "should not restore the opted-out provider's UID"
        );
    }
}
