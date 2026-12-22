use super::*;

const ARTICLE: &[u8] = b"<html><head></head><body>Example article</body></html>";

fn reader(encoding: &str) -> Request<EdgeBody> {
    let mut request = navigation_request();
    request.headers_mut().insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_str(encoding).expect("should build reader encoding"),
    );
    request
}

fn assert_offloaded(response: &Response<EdgeBody>) {
    assert!(offloaded(response));
    let headers = response.headers();
    assert!(
        !headers.contains_key(HEADER_X_COMPRESS_HINT),
        "only the sender sets the hint"
    );
    assert!(!headers.contains_key(header::CONTENT_ENCODING));
    assert!(!headers.contains_key(header::CONTENT_LENGTH));
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .expect("should read privacy")
            .contains("private")
    );
    assert!(headers.get_all(header::VARY).iter().any(|v| {
        v.to_str().is_ok_and(|v| {
            v.split(',').any(|name| {
                name.trim() == "*" || name.trim().eq_ignore_ascii_case("accept-encoding")
            })
        })
    }));
}

#[tokio::test]
async fn identity_delivery_decodes_before_inline_and_eof_processing() {
    let settings = Arc::new(allow_eof_test_settings(settings_with_bidder("inline")));
    for finish in ["inline", "replace", "unchanged"] {
        for finalizer in [Finalizer::Streaming, Finalizer::Buffered] {
            let mut expected = None;
            for (encoding, wire) in [
                ("identity", ARTICLE.to_vec()),
                ("gzip", gzip_encode(ARTICLE)),
                ("deflate", deflate_encode(ARTICLE)),
                ("br", brotli_encode(ARTICLE)),
            ] {
                let registry = match finish {
                    "replace" => IntegrationRegistry::from_html_stream_processors(vec![Arc::new(
                        TerminalTestFactory,
                    )]),
                    "unchanged" => {
                        IntegrationRegistry::from_html_stream_processors(vec![Arc::new(
                            CountingTerminalFactory(Arc::new(AtomicUsize::new(0))),
                        )])
                    }
                    _ => IntegrationRegistry::new(&settings).expect("should build registry"),
                };
                let stub = PublisherUpstream::new();
                let services = services(&stub, Arc::new(MemoryTemplateCache::default()));
                queue_winning_bid(&stub.client, STUB_BID_CPM);
                stub.queue_origin_reply(
                    ScriptedReply::status(StatusCode::OK)
                        .header("content-type", "text/html")
                        .header("content-encoding", encoding)
                        .header("content-length", &wire.len().to_string())
                        .header("vary", "Origin")
                        .chunks(wire.chunks(7).map(bytes::Bytes::copy_from_slice).collect()),
                );
                let response = run_with_registry(
                    &settings,
                    &services,
                    capable(reader("br, gzip, deflate")),
                    gpc_reader(Jurisdiction::NonRegulated, false),
                    crate::auction::build_orchestrator(&settings)
                        .expect("should build orchestrator"),
                    registry,
                    finalizer,
                )
                .await;
                assert_offloaded(&response);
                assert_eq!(
                    response.body().is_stream(),
                    matches!(finalizer, Finalizer::Streaming)
                );
                assert_eq!(response.headers()[header::VARY], "Origin");
                let bytes = body_of(response).await;
                let html = std::str::from_utf8(&bytes).expect("should emit identity HTML");
                assert!(html.contains("Example article") && html.contains("3.50"));
                assert_eq!(
                    html.ends_with("<!--example-finalized-->"),
                    finish == "replace"
                );
                assert_eq!(
                    expected.get_or_insert_with(|| bytes.clone()),
                    &bytes,
                    "origin coding must not change rewritten HTML"
                );
                assert_eq!(
                    stub.origin_requests()[0].headers[header::ACCEPT_ENCODING],
                    "gzip, deflate, br"
                );
            }
        }
    }
}

#[tokio::test]
async fn identity_delivery_emits_decoded_prefix_before_origin_eof_and_auction() {
    use futures::{FutureExt as _, StreamExt as _};

    let stub = PublisherUpstream::new();
    let settings = Arc::new(settings_with_bidder("inline"));
    let services = services(&stub, Arc::new(MemoryTemplateCache::default()));
    let (bid, release) = ScriptedReply::status(StatusCode::NO_CONTENT).held();
    stub.client
        .respond_to(Method::POST, STUB_BIDDER_ENDPOINT, bid);
    let polls = Arc::new(AtomicUsize::new(0));
    stub.queue_origin_reply(
        ScriptedReply::status(StatusCode::OK)
            .header("content-type", "Text/HTML; charset=utf-8")
            .header("content-encoding", "gzip")
            .counting_body_polls(&polls)
            .chunks(vec![bytes::Bytes::from(gzip_encode(ARTICLE))]),
    );

    let response = run(&settings, &services, capable(reader("gzip"))).await;
    assert_offloaded(&response);
    let mut stream = response
        .into_body()
        .into_stream()
        .expect("should keep a lazy body");
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    let mut prefix = Vec::new();
    while let Some(chunk) = stream.next().now_or_never() {
        prefix.extend_from_slice(
            &chunk
                .expect("should pause at the bid")
                .expect("should stream the prefix"),
        );
    }
    assert_eq!(
        polls.load(Ordering::SeqCst),
        1,
        "should not read origin EOF before the seam"
    );
    assert!(release.is_awaited(), "the bid must still be in flight");
    let prefix = std::str::from_utf8(&prefix).expect("should emit identity HTML");
    assert!(prefix.contains("Example article") && !prefix.contains("var b=JSON.parse("));

    release.release();
    let mut tail = Vec::new();
    while let Some(chunk) = stream.next().await {
        tail.extend_from_slice(&chunk.expect("should finish the response"));
    }
    assert!(
        String::from_utf8(tail)
            .expect("should decode the tail")
            .contains("var b=JSON.parse(")
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedDelivery {
    Offloaded,
    Identity,
    Gzip,
    Brotli,
    Deflate,
}

impl ExpectedDelivery {
    async fn decode(self, response: Response<EdgeBody>) -> Vec<u8> {
        let headers = response.headers();
        assert_eq!(headers[header::VARY], "Accept-Encoding");
        assert!(
            headers[header::CACHE_CONTROL]
                .to_str()
                .expect("should read policy")
                .contains("private")
        );
        if self == Self::Offloaded {
            assert_offloaded(&response);
        } else {
            assert!(!offloaded(&response));
        }
        let coding = headers.get(header::CONTENT_ENCODING).cloned();
        let bytes = body_of(response).await;
        match (self, coding.as_ref().map(HeaderValue::as_bytes)) {
            (Self::Offloaded | Self::Identity, None) => bytes,
            (Self::Gzip, Some(b"gzip")) => gzip_decode(&bytes),
            (Self::Brotli, Some(b"br")) => brotli_decode(&bytes),
            (Self::Deflate, Some(b"deflate")) => deflate_decode(&bytes),
            _ => panic!("expected {self:?}, got Content-Encoding {coding:?}"),
        }
    }
}

#[tokio::test]
async fn one_identity_template_is_negotiated_per_reader_on_miss_hit_and_fallback() {
    use ExpectedDelivery::{Brotli, Deflate, Gzip, Identity, Offloaded};
    let settings = Arc::new(settings_with_mode("esi"));
    for finalizer in [Finalizer::Streaming, Finalizer::Buffered] {
        let mut prefer_identity = reader("gzip;q=0.5");
        prefer_identity.headers_mut().append(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        for (cold, expected, fail_assembly) in [
            (reader("gzip"), Gzip, false),
            (prefer_identity, Identity, true),
            (capable(reader("br, gzip")), Offloaded, false),
            (capable(reader("br, gzip")), Offloaded, true),
        ] {
            let stub = PublisherUpstream::new();
            let cache = Arc::new(MemoryTemplateCache::default());
            let assembler = Arc::new(RecordingTemplateAssembler::default());
            assembler.fail.store(fail_assembly, Ordering::Relaxed);
            assembler.require_store_before_call(Arc::clone(&cache.insert_completed));
            let services = services_with_assembler(&stub, Arc::clone(&cache), assembler);
            stub.queue_origin(
                200,
                gzip_encode(ARTICLE),
                vec![
                    ("content-type", "text/html; charset=utf-8"),
                    ("content-encoding", "gzip"),
                    ("cache-control", "public, max-age=300"),
                    ("vary", "Accept-Encoding"),
                ],
            );
            let response = run_via(&settings, &services, cold, finalizer).await;
            assert_eq!(
                response.headers()[HEADER_X_TS_TEMPLATE_CACHE],
                "miss-stored"
            );
            assert_eq!(
                response.headers()[HEADER_X_TS_ASSEMBLY],
                if fail_assembly {
                    "byte-seam-fallback"
                } else {
                    "esi-parser"
                }
            );
            let identity = expected.decode(response).await;
            let html = std::str::from_utf8(&identity).expect("should decode assembled HTML");
            assert!(html.contains("Example article") && html.contains("scheduleInitialAdInit"));
            assert!(!html.contains(AD_ASSEMBLY_SEAM));

            for (request, expected) in [
                (navigation_request(), Identity),
                (reader("gzip"), Gzip),
                (reader("br, gzip;q=0.5"), Brotli),
                (capable(reader("br, gzip")), Offloaded),
                (capable(reader("deflate, identity;q=0")), Deflate),
            ] {
                let response = run_via(&settings, &services, request, finalizer).await;
                assert_eq!(response.headers()[HEADER_X_TS_TEMPLATE_CACHE], "hit");
                assert_eq!(response.headers()[HEADER_X_TS_ASSEMBLY], "byte-seam");
                assert_eq!(
                    response.body().is_stream(),
                    matches!(finalizer, Finalizer::Streaming)
                );
                assert_eq!(expected.decode(response).await, identity, "{expected:?}");
            }
            let mut prefetch = prefetch_navigation_request();
            prefetch
                .headers_mut()
                .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
            let response = run_via(&settings, &services, capable(prefetch), finalizer).await;
            assert_eq!(response.headers()[HEADER_X_TS_TEMPLATE_CACHE], "hit");
            let html =
                String::from_utf8(Gzip.decode(response).await).expect("should decode prefetch");
            assert!(html.contains("Example article"));
            let requests = stub.origin_requests();
            assert_eq!(requests.len(), 1);
            if expected == Identity {
                assert_eq!(requests[0].headers[header::ACCEPT_ENCODING], "gzip");
            }
            let entries = cache
                .entries
                .lock()
                .expect("should inspect stored template");
            let entry = entries.values().next().expect("should store template");
            assert_eq!(entry.metadata.content_encoding, "identity");
            assert!(
                std::str::from_utf8(&entry.body)
                    .expect("should store HTML")
                    .contains(AD_ASSEMBLY_SEAM)
            );
        }
    }
}

#[tokio::test]
async fn delivery_offload_negotiation_and_capability_are_independent() {
    let settings = Arc::new(settings_with_mode("inline"));
    for (encoding, supported) in [
        (None, true),
        (Some(""), true),
        (Some("identity"), true),
        (Some("gzip, identity;q=0"), true),
        (Some("br, identity;q=0"), true),
        (Some("deflate, identity;q=0"), false),
        (Some("*;q=0"), false),
        (Some("zstd, identity;q=0"), false),
        (Some("gzip;q=broken"), false),
    ] {
        for available in [false, true] {
            let stub = PublisherUpstream::new();
            let services = services(&stub, Arc::new(MemoryTemplateCache::default()));
            stub.queue_origin(
                200,
                deflate_encode(ARTICLE),
                vec![
                    ("content-type", "text/html"),
                    ("content-encoding", "deflate"),
                ],
            );
            let request = encoding.map_or_else(navigation_request, reader);
            let request = if available { capable(request) } else { request };
            let response = run_via(&settings, &services, request, Finalizer::Buffered).await;
            let decoded = if available && supported {
                assert_offloaded(&response);
                body_of(response).await
            } else {
                assert!(!offloaded(&response), "should not offload {encoding:?}");
                assert_eq!(response.headers()[header::CONTENT_ENCODING], "deflate");
                deflate_decode(&body_of(response).await)
            };
            assert!(
                String::from_utf8(decoded)
                    .expect("should decode HTML")
                    .contains("Example article")
            );
        }
    }
}

#[tokio::test]
async fn delivery_offload_excludes_unmodified_and_non_ssat_responses() {
    for (status, content_type, eligible, method, range) in [
        (200, "text/html", false, Method::GET, false),
        (200, "text/css", true, Method::GET, false),
        (
            200,
            r#"multipart/related; type="text/html""#,
            true,
            Method::GET,
            false,
        ),
        (200, "text/htmlx", true, Method::GET, false),
        (302, "text/html", true, Method::GET, false),
        (404, "text/html", true, Method::GET, false),
        (500, "text/html", true, Method::GET, false),
        (200, "text/html", true, Method::HEAD, false),
        (204, "text/html", true, Method::GET, false),
        (205, "text/html", true, Method::GET, false),
        (304, "text/html", true, Method::GET, false),
        (206, "text/html", true, Method::GET, true),
        (200, "text/html", true, Method::GET, true),
    ] {
        let mut settings = settings_with_mode("inline");
        settings.auction.enabled = eligible;
        let stub = PublisherUpstream::new();
        let services = services(&stub, Arc::new(MemoryTemplateCache::default()));
        let mut headers = vec![("content-type", content_type), ("content-encoding", "gzip")];
        if range {
            headers.push(("content-range", "bytes 0-9/100"));
        }
        stub.queue_origin(status, gzip_encode(ARTICLE), headers);
        let mut request = capable(reader("br, gzip"));
        *request.method_mut() = method.clone();
        let response = run(&Arc::new(settings), &services, request).await;
        assert!(
            !offloaded(&response),
            "should not offload {method} {status} {content_type}"
        );
        let carries_body = response_carries_body(&method, response.status());
        let gzip = response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|v| v == "gzip");
        let body = body_of(response).await;
        assert_eq!(!body.is_empty(), carries_body);
        if carries_body && status != 304 {
            assert!(gzip && !gzip_decode(&body).is_empty());
        }
    }
}
