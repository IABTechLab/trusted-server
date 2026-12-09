//! The one-KV-write-per-page-load rule, enforced by types.
//!
//! A request classified as a browser document navigation receives a
//! [`NavigationPermit`]. Once the final response status is known it becomes a
//! [`PageLoadWrite`], which [`KvIdentityGraph::commit_page_load`] consumes.
//! Neither type is `Clone`, so one navigation makes at most one write before
//! its response.
//!
//! Four writes fall outside this rule. [`AfterResponseWrite`], confirmed
//! alongside the page load's permit, allows one follow-up update after the
//! response has been sent, carrying only the results of after-response
//! identity lookups. The graph spends it once and makes its one bounded
//! update under it, so at most one follow-up update lands. A consent
//! withdrawal's tombstone is a privacy write on any request that carries the
//! EC cookie, and takes no permit. Auction body EIDs use a separate
//! conditional update of an existing live row; that operation cannot create
//! or recover identity and never receives a navigation permit. Partner
//! identify, which holds no navigation permit, saves a lazily
//! evaluated `cluster_size` to a live row in one best-effort conditional
//! write that also renews the row's TTL.
//!
//! [`KvIdentityGraph::commit_page_load`]: super::kv::KvIdentityGraph::commit_page_load

use edgezero_core::body::Body as EdgeBody;
use error_stack::Report;
use http::{Request, StatusCode};

use super::EcKvSnapshot;
use super::kv_types::KvEntry;
use crate::error::TrustedServerError;
use crate::http_util::is_navigation_request;

/// Issued to a request classified as a page-load navigation.
#[derive(Debug)]
pub struct NavigationPermit(());

impl NavigationPermit {
    /// Authorizes the single write of an admitted same-origin EC POST.
    ///
    /// Called only by the shared EC route after bounded consent validation.
    pub(crate) fn for_ec_route() -> Self {
        Self(())
    }

    /// Returns a permit when `request` is a browser document navigation per
    /// [`is_navigation_request`]: `Sec-Fetch-Dest: document`, or, without
    /// Fetch Metadata, an `Accept` header naming `text/html`.
    ///
    /// This classifier checks navigation signals independently of method.
    ///
    /// Call once per request, from the publisher-proxy route only.
    #[must_use]
    pub fn classify(request: &Request<EdgeBody>) -> Option<Self> {
        is_navigation_request(request).then_some(Self(()))
    }

    /// Confirms the permit once the final response status is known.
    ///
    /// Returns `None` for a redirect (301, 302, 303, 307, 308): the redirect
    /// target is the page load. Other 3xx statuses, such as 304 Not Modified,
    /// are the page load itself and keep the permit.
    #[must_use]
    pub fn confirm(self, status: StatusCode) -> Option<PageLoadWrite> {
        (!Self::is_redirect(status)).then_some(PageLoadWrite(()))
    }

    /// Confirms the permit like [`Self::confirm`] and also issues the
    /// navigation's [`AfterResponseWrite`].
    ///
    /// Returns `None` for a redirect, which makes neither write.
    #[must_use]
    pub fn confirm_with_after_response(
        self,
        status: StatusCode,
    ) -> Option<(PageLoadWrite, AfterResponseWrite)> {
        self.confirm(status)
            .map(|permit| (permit, AfterResponseWrite(())))
    }

    /// Whether `status` is a redirect (301, 302, 303, 307, 308) on which the
    /// page load's write is skipped.
    ///
    /// Callers use this to drop work, such as pending identity lookups, whose
    /// only purpose is that write.
    #[must_use]
    pub fn is_redirect(status: StatusCode) -> bool {
        matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        )
    }

    /// Builds a permit without a request, for tests.
    #[cfg(test)]
    #[must_use]
    pub fn for_test() -> Self {
        Self(())
    }
}

/// Proof that the current request may make the page load's single KV write.
#[derive(Debug)]
pub struct PageLoadWrite(());

impl PageLoadWrite {
    /// Consumes the permit. Called only by the write itself.
    pub(crate) fn spend(self) {}
}

/// Proof that the current navigation may make one follow-up update after its
/// response has been sent.
///
/// Issued only by [`NavigationPermit::confirm_with_after_response`] and
/// consumed by [`KvIdentityGraph::commit_after_response`], which spends it
/// before its first read, whether or not a write follows. That call's bounded
/// update re-reads and re-plans only after a write that lost its CAS and so
/// wrote nothing, and stops at the first write that lands, so at most one
/// follow-up write lands. It is not `Clone`, so a navigation makes that call
/// at most once.
///
/// [`KvIdentityGraph::commit_after_response`]: super::kv::KvIdentityGraph::commit_after_response
#[derive(Debug)]
pub struct AfterResponseWrite(());

impl AfterResponseWrite {
    /// Consumes the permit. Called only by the write itself.
    pub(crate) fn spend(self) {}

    /// Builds a permit without a navigation, for tests.
    #[cfg(test)]
    #[must_use]
    pub fn for_test() -> Self {
        Self(())
    }
}

/// What [`KvIdentityGraph::commit_after_response`] did.
///
/// [`KvIdentityGraph::commit_after_response`]: super::kv::KvIdentityGraph::commit_after_response
#[derive(Debug)]
#[must_use]
pub struct AfterResponseCommit<S> {
    /// `Ok` when the update landed.
    pub result: Result<(), AfterResponseRejection<S>>,
    /// The number of attempts that lost their CAS.
    pub conflicts: u8,
}

/// Why a follow-up update did not land.
#[derive(Debug)]
pub enum AfterResponseRejection<S> {
    /// The plan for the row as read has nothing to write, for the reason the
    /// planner gave.
    Skipped(S),
    /// The row changed since each read, the retry's included, so the results
    /// are dropped.
    Conflict,
    /// After a lost CAS, the re-read returned the generation that had just
    /// lost or no row at all, though the lost CAS proves the row exists at a
    /// newer generation, so the results are dropped without a second write.
    StaleRead,
    /// Reading or writing the row failed in the store's conditional update,
    /// or the row as read could not be parsed. It was not retried.
    StoreFailed(Report<TrustedServerError>),
    /// The planned row could not be serialized, or the single guarded write
    /// of a store without a conditional update failed.
    WriteFailed(Report<KvWriteError>),
}

/// KV generation a conditional write expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generation(u64);

impl Generation {
    /// Reads the generation captured in `snapshot` for `ec_id`.
    ///
    /// Returns `None` when the snapshot has no generation, so no blind
    /// overwrite can be planned.
    #[must_use]
    pub fn of(snapshot: &EcKvSnapshot, ec_id: &str) -> Option<Self> {
        snapshot.generation_for(ec_id).map(Self)
    }

    /// The raw generation.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// The single row change of a navigation, with its CAS precondition.
#[derive(Debug)]
pub enum RowChange {
    /// Create a row that must not exist (new EC or orphan recovery).
    Create(KvEntry),
    /// Replace the row only if it is still at `expected`.
    Update {
        /// The full new row.
        entry: KvEntry,
        /// Generation the row must still have.
        expected: Generation,
    },
}

/// Why the single write did not land.
#[derive(Debug, derive_more::Display)]
pub enum KvWriteError {
    /// The row changed since it was read.
    #[display("row changed since it was read")]
    Conflict,
    /// A create found an existing row.
    #[display("row already exists")]
    AlreadyExists,
    /// The KV store rejected the write.
    #[display("KV store rejected the write")]
    Store,
}

impl core::error::Error for KvWriteError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ec::kv::KvIdentityGraph;
    use crate::ec::kv_types::KvEntry;

    fn request(headers: &[(&str, &str)]) -> http::Request<EdgeBody> {
        let mut builder = http::Request::builder()
            .method(http::Method::GET)
            .uri("https://www.example.com/");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder
            .body(EdgeBody::empty())
            .expect("should build request")
    }

    const DOCUMENT: [(&str, &str); 2] = [
        ("sec-fetch-dest", "document"),
        ("sec-fetch-mode", "navigate"),
    ];

    #[test]
    fn classify_accepts_top_level_document_navigation() {
        assert!(
            NavigationPermit::classify(&request(&DOCUMENT)).is_some(),
            "should permit navigation"
        );
    }

    #[test]
    fn classify_follows_the_shared_navigation_rule() {
        assert!(
            NavigationPermit::classify(&request(&[("sec-fetch-dest", "document")])).is_some(),
            "should permit a document navigation without Sec-Fetch-Mode"
        );
        assert!(
            NavigationPermit::classify(&request(&[("accept", "text/html")])).is_some(),
            "should fall back to an Accept header naming text/html without Fetch Metadata"
        );
        assert!(
            NavigationPermit::classify(&request(&[])).is_none(),
            "should reject without fetch metadata or an HTML Accept header"
        );
        assert!(
            NavigationPermit::classify(&request(&[
                ("sec-fetch-dest", "iframe"),
                ("sec-fetch-mode", "navigate")
            ]))
            .is_none(),
            "should reject iframe"
        );
        assert!(
            NavigationPermit::classify(&request(&[
                ("sec-fetch-dest", "image"),
                ("accept", "text/html")
            ]))
            .is_none(),
            "should prefer Sec-Fetch-Dest over the Accept fallback"
        );
    }

    #[test]
    fn confirm_rejects_redirects() {
        assert!(
            NavigationPermit::for_test()
                .confirm(http::StatusCode::FOUND)
                .is_none(),
            "should not write on redirect"
        );
        assert!(
            NavigationPermit::for_test()
                .confirm(http::StatusCode::NOT_FOUND)
                .is_some(),
            "should write on error page"
        );
    }

    #[test]
    fn confirm_keeps_not_modified_and_drops_redirects() {
        assert!(
            NavigationPermit::for_test()
                .confirm(http::StatusCode::NOT_MODIFIED)
                .is_some(),
            "should write on 304 Not Modified"
        );
        for status in [
            http::StatusCode::FOUND,
            http::StatusCode::TEMPORARY_REDIRECT,
        ] {
            assert!(
                NavigationPermit::for_test().confirm(status).is_none(),
                "should not write on redirect {status}"
            );
        }
    }

    #[test]
    fn is_redirect_matches_only_write_skipping_statuses() {
        for status in [
            http::StatusCode::MOVED_PERMANENTLY,
            http::StatusCode::FOUND,
            http::StatusCode::SEE_OTHER,
            http::StatusCode::TEMPORARY_REDIRECT,
            http::StatusCode::PERMANENT_REDIRECT,
        ] {
            assert!(
                NavigationPermit::is_redirect(status),
                "should treat {status} as a redirect"
            );
        }
        for status in [http::StatusCode::OK, http::StatusCode::NOT_MODIFIED] {
            assert!(
                !NavigationPermit::is_redirect(status),
                "should not treat {status} as a redirect"
            );
        }
    }

    fn permit() -> PageLoadWrite {
        NavigationPermit::for_test()
            .confirm(http::StatusCode::OK)
            .expect("should confirm")
    }

    fn live_entry() -> KvEntry {
        let mut entry = KvEntry::tombstone(1000);
        entry.consent.ok = true;
        entry
    }

    #[tokio::test(flavor = "current_thread")]
    async fn commit_create_reports_existing_row() {
        let graph = KvIdentityGraph::in_memory("page_load");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        graph
            .commit_page_load(permit(), &ec_id, RowChange::Create(live_entry()))
            .await
            .expect("should create row");

        let error = graph
            .commit_page_load(permit(), &ec_id, RowChange::Create(live_entry()))
            .await
            .expect_err("should refuse second create");

        assert!(
            matches!(error.current_context(), KvWriteError::AlreadyExists),
            "should report existing row"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn commit_update_with_stale_generation_conflicts_without_retry() {
        let graph = KvIdentityGraph::in_memory("page_load");
        let ec_id = format!("{}.ABC123", "a".repeat(64));
        graph
            .create(&ec_id, &live_entry())
            .await
            .expect("should seed row");
        let snapshot = graph.load_snapshot(&ec_id).await;
        let expected = Generation::of(&snapshot, &ec_id).expect("should read generation");
        graph
            .create_or_revive(&ec_id, &live_entry())
            .await
            .expect("should no-op on live row");
        graph
            .commit_page_load(
                permit(),
                &ec_id,
                RowChange::Update {
                    entry: live_entry(),
                    expected,
                },
            )
            .await
            .expect("should write at current generation");

        let error = graph
            .commit_page_load(
                permit(),
                &ec_id,
                RowChange::Update {
                    entry: live_entry(),
                    expected,
                },
            )
            .await
            .expect_err("should reject stale generation");

        assert!(
            matches!(error.current_context(), KvWriteError::Conflict),
            "should report conflict"
        );
    }
}
