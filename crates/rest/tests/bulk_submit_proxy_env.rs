//! `$bulk-submit` fetches made through the proxy named in `HTTP_PROXY` (#3136).
//!
//! With a proxy set the HTTP client hands a DNS name to the proxy and never
//! resolves it, so the fetcher resolves the name itself first and refuses one
//! that points at a loopback or private address; the proxy's own host is the
//! operator's choice and may be on one.
//!
//! The only test in its binary: it sets process environment variables, which
//! would race any other test reading the environment.

use helios_persistence::TenantId;
use helios_persistence::core::SubmitInputFetcher;
use helios_rest::bulk_submit_fetcher::HttpSubmitInputFetcher;
use wiremock::matchers::{any, header};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The hosts the requests received by `proxy` were addressed to.
async fn hosts_asked_for(proxy: &MockServer) -> Vec<String> {
    proxy
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.host_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn a_proxied_fetch_refuses_a_name_that_resolves_inward_and_reaches_a_proxy_named_by_one() {
    let proxy = MockServer::start().await;
    // Mounted first, so it answers the request that carries the header.
    Mock::given(header("x-case", "redirect"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", "http://localhost:1/secret.ndjson"),
        )
        .mount(&proxy)
        .await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"output":[]}"#, "application/json"),
        )
        .mount(&proxy)
        .await;

    // The proxy is named by a host that resolves to loopback.
    let proxy_url = format!("http://localhost:{}", proxy.address().port());
    unsafe {
        std::env::set_var("HTTP_PROXY", proxy_url.as_str());
        std::env::set_var("http_proxy", proxy_url.as_str());
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }

    let tenant = TenantId::new("t");
    let fetcher = HttpSubmitInputFetcher::new(None, "system/*.rs".to_string());

    // A name this host cannot resolve is handed to the proxy, which is
    // reached although its own name resolves to loopback.
    fetcher
        .fetch_manifest(
            &tenant,
            None,
            "http://provider.invalid/manifest.json",
            &[],
            &[],
            None,
        )
        .await
        .expect("the manifest is fetched through the proxy");
    assert_eq!(hosts_asked_for(&proxy).await, ["provider.invalid"]);

    // A name that resolves to loopback is refused before the proxy sees it.
    let error = fetcher
        .fetch_manifest(
            &tenant,
            None,
            "http://localhost:1/manifest.json",
            &[],
            &[],
            None,
        )
        .await
        .expect_err("a name that resolves inward is refused")
        .to_string();
    assert!(error.contains("is not a permitted destination"), "{error}");
    let size = fetcher
        .file_size(
            &tenant,
            None,
            "http://localhost:1/file.ndjson",
            &[],
            false,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(size, None);
    assert_eq!(hosts_asked_for(&proxy).await, ["provider.invalid"]);

    // Nor is a redirect to such a name followed.
    fetcher
        .fetch_manifest(
            &tenant,
            None,
            "http://provider.invalid/redirect.json",
            &[("X-Case".to_string(), "redirect".to_string())],
            &[],
            None,
        )
        .await
        .expect_err("the redirect is not followed");
    let hosts = hosts_asked_for(&proxy).await;
    assert!(hosts.len() >= 2, "{hosts:?}");
    assert!(
        hosts.iter().all(|host| host == "provider.invalid"),
        "{hosts:?}"
    );
}
