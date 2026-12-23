//! Offline tests for the native 3GPP title-page source.

mod support;

use std::net::TcpListener;
use std::time::{Duration, Instant};

use glue_3gpp::{
    parse_series_page, series_url, series_url_with_template, validate_series, NativeTitleSource,
    TitlePageSource, DEFAULT_TITLE_SOURCE_BASE_URL, DEFAULT_TITLE_SOURCE_TIMEOUT,
    DEFAULT_TITLE_SOURCE_USER_AGENT, MAX_TITLE_PAGE_BYTES,
};
use support::fake_http::{FakeHttpResponse, FakeHttpServer};

const SERIES_33_PAGE: &str = r#"
<table>
  <tr><td>TS <a href="/dynareport/33117.htm">33.117</a></td>
      <td>Catalogue of general security assurance requirements</td></tr>
  <tr><td>TR <a href="/dynareport/33858.htm">33.858</a></td>
      <td>Study on security aspects of enhanced support of Non-Public Networks</td></tr>
</table>
"#;

fn template_for(server: &FakeHttpServer) -> String {
    format!(
        "{}/dynareport?code={{series}}-series.htm",
        server.base_url()
    )
}

#[test]
fn url_builder_validates_series_and_substitutes_template() {
    assert_eq!(
        series_url("33").unwrap(),
        "https://www.3gpp.org/dynareport?code=33-series.htm"
    );
    assert_eq!(
        series_url_with_template("http://127.0.0.1:9/pages/{series}.html", "24").unwrap(),
        "http://127.0.0.1:9/pages/24.html"
    );
    assert_eq!(validate_series("21"), Ok(()));
    assert_eq!(validate_series("38"), Ok(()));

    let oversized = "x".repeat(200);
    for invalid in [
        "",
        "3",
        "333",
        "3a",
        " 33",
        "33 ",
        "33/../24",
        "33?code=24",
        "33#fragment",
        "33\n",
        "３３",
        oversized.as_str(),
    ] {
        let error = series_url(invalid).unwrap_err();
        assert!(
            error.contains("invalid series"),
            "unexpected error for {invalid:?}: {error}"
        );
        assert!(
            error.chars().count() <= 120,
            "error should stay bounded for oversized input: {error}"
        );
        assert!(error.contains("expected exactly two ASCII digits"));
    }

    let missing_placeholder =
        series_url_with_template("https://example.test/page", "33").unwrap_err();
    assert!(missing_placeholder.contains("{series}"));
}

#[test]
fn source_defaults_and_types_are_send_sync_object_safe() {
    fn assert_send_sync<T: Send + Sync + ?Sized>() {}
    assert_send_sync::<NativeTitleSource>();
    assert_send_sync::<Box<dyn TitlePageSource>>();

    let source = NativeTitleSource::new();
    assert_eq!(source.base_url(), DEFAULT_TITLE_SOURCE_BASE_URL);
    assert_eq!(source.timeout(), DEFAULT_TITLE_SOURCE_TIMEOUT);
    assert_eq!(source.timeout(), Duration::from_secs(30));
    assert_eq!(source.user_agent(), DEFAULT_TITLE_SOURCE_USER_AGENT);
    assert!(source.user_agent().contains("Chrome/120.0"));
    assert_eq!(source.max_response_bytes(), MAX_TITLE_PAGE_BYTES);
    assert_eq!(MAX_TITLE_PAGE_BYTES, 4 * 1024 * 1024);
    assert_eq!(
        source.url_for("33").unwrap(),
        "https://www.3gpp.org/dynareport?code=33-series.htm"
    );

    let debug = format!("{source:?}");
    assert!(debug.contains("NativeTitleSource"));
    assert!(debug.contains("injected_agent: false"));

    let closure = |series: &str| Ok(format!("page-{series}"));
    assert_eq!(closure.fetch_series("33").unwrap(), "page-33");
}

#[test]
fn fetch_series_success_parses_page_and_sends_configured_headers() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route(
        "GET",
        "/dynareport",
        FakeHttpResponse::ok(SERIES_33_PAGE.as_bytes()),
    );
    let custom_agent = "glue-test-agent/1.0";
    let source = NativeTitleSource::new()
        .with_base_url(template_for(&server))
        .with_timeout(Duration::from_secs(2))
        .with_user_agent(custom_agent);

    let page = source.fetch_series("33").unwrap();
    assert_eq!(page, SERIES_33_PAGE);
    let parsed = parse_series_page(&page, Some("33"));
    assert_eq!(parsed["33.117"].doc_type, "TS");
    assert_eq!(
        parsed["33.117"].title,
        "Catalogue of general security assurance requirements"
    );
    assert!(parsed["33.858"]
        .title
        .starts_with("Study on security aspects"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/dynareport?code=33-series.htm");
    assert_eq!(requests[0].path, "/dynareport");
    assert_eq!(requests[0].header("user-agent"), Some(custom_agent));
    assert_eq!(requests[0].header("accept-encoding"), Some("identity"));
    assert_eq!(server.total_requests(), 1);
}

#[test]
fn injected_agent_is_used_and_invalid_series_never_contacts_server() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route(
        "GET",
        "/dynareport",
        FakeHttpResponse::ok(SERIES_33_PAGE.as_bytes()),
    );
    let agent = ureq::AgentBuilder::new().build();
    let source = NativeTitleSource::new()
        .with_base_url(template_for(&server))
        .with_agent(agent)
        .with_timeout(Duration::from_secs(2));
    assert!(format!("{source:?}").contains("injected_agent: true"));

    assert!(source.fetch_series("33").is_ok());
    let error = source.fetch_series("33/../24").unwrap_err();
    assert!(error.contains("invalid series"));
    assert_eq!(server.total_requests(), 1);
}

#[test]
fn http_failure_statuses_map_to_bounded_errors() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route(
        "GET",
        "/dynareport",
        FakeHttpResponse::status(404).body("missing"),
    );
    let source = NativeTitleSource::new()
        .with_base_url(template_for(&server))
        .with_timeout(Duration::from_secs(2));
    let error = source.fetch_series("33").unwrap_err();
    assert!(error.contains("HTTP 404"), "{error}");
    assert!(error.contains("33-series.htm"));
    assert!(!error.contains("missing"));

    let server_500 = FakeHttpServer::start().unwrap();
    server_500.add_route(
        "GET",
        "/dynareport",
        FakeHttpResponse::status(500).body(vec![b'x'; 4096]),
    );
    let source_500 = NativeTitleSource::new()
        .with_base_url(template_for(&server_500))
        .with_timeout(Duration::from_secs(2));
    let error = source_500.fetch_series("33").unwrap_err();
    assert!(error.contains("HTTP 500"), "{error}");
    assert!(error.chars().count() <= 500);
}

#[test]
fn request_timeout_and_connection_errors_are_bounded() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route(
        "GET",
        "/dynareport",
        FakeHttpResponse::ok(SERIES_33_PAGE.as_bytes()).stall_ms(700),
    );
    let source = NativeTitleSource::new()
        .with_base_url(template_for(&server))
        .with_timeout(Duration::from_millis(120));
    let started = Instant::now();
    let error = source.fetch_series("33").unwrap_err();
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "timeout should abort promptly, took {:?}",
        started.elapsed()
    );
    assert!(
        error.contains("timed out") || error.contains("timeout"),
        "{error}"
    );
    assert!(error.chars().count() <= 500);

    // Reserve and immediately release a local port so connecting is refused
    // without contacting any external address.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let refused = NativeTitleSource::new()
        .with_base_url(format!(
            "http://127.0.0.1:{port}/dynareport?code={{series}}-series.htm"
        ))
        .with_timeout(Duration::from_millis(500));
    let error = refused.fetch_series("33").unwrap_err();
    assert!(error.contains("request failed"), "{error}");
    assert!(error.chars().count() <= 500);
}

#[test]
fn oversized_declared_and_streamed_responses_are_rejected() {
    let server = FakeHttpServer::start().unwrap();
    server.add_route("GET", "/dynareport", FakeHttpResponse::ok(vec![b'a'; 256]));
    let source = NativeTitleSource::new()
        .with_base_url(template_for(&server))
        .with_timeout(Duration::from_secs(2))
        .with_max_response_bytes(64);
    let error = source.fetch_series("33").unwrap_err();
    assert!(error.contains("exceeds limit of 64 bytes"), "{error}");
    assert_eq!(source.max_response_bytes(), 64);

    // Chunked response has no Content-Length; the read is bounded too.
    let chunked_server = FakeHttpServer::start().unwrap();
    chunked_server.add_route(
        "GET",
        "/dynareport",
        FakeHttpResponse::ok(vec![b'b'; 256]).chunked(),
    );
    let chunked_source = NativeTitleSource::new()
        .with_base_url(template_for(&chunked_server))
        .with_timeout(Duration::from_secs(2))
        .with_max_response_bytes(64);
    let error = chunked_source.fetch_series("33").unwrap_err();
    assert!(error.contains("exceeds limit of 64 bytes"), "{error}");
}

#[test]
fn response_read_errors_are_mapped_without_panicking() {
    let server = FakeHttpServer::start().unwrap();
    let mut response = FakeHttpResponse::ok(SERIES_33_PAGE.as_bytes());
    response.declared_length = Some(100_000);
    response.truncate_after = Some(16);
    server.add_route("GET", "/dynareport", response);
    let source = NativeTitleSource::new()
        .with_base_url(template_for(&server))
        .with_timeout(Duration::from_secs(2));
    // A truncated body either errors or returns the partial bytes; either way
    // the call must return normally and never panic.
    match source.fetch_series("33") {
        Ok(body) => assert!(body.len() <= 16),
        Err(error) => {
            assert!(!error.is_empty());
            assert!(error.chars().count() <= 500);
        }
    }
}
