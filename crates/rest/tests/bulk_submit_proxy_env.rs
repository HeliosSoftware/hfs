//! `$bulk-submit` fetches made through the proxy named in `HTTP_PROXY` (#3136).
//!
//! With a proxy set the HTTP client hands a DNS name to the proxy and never
//! resolves it, so the fetcher resolves the name itself first and refuses one
//! that points at a loopback or private address; the proxy's own host is the
//! operator's choice and may be on one. The submitter reads the same error
//! for that name as for one the proxy could not reach (#3649), and a request
//! that its key or its token refuses reads the same for both names (#3807).
//!
//! The only test in its binary: it sets process environment variables, which
//! would race any other test reading the environment.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use helios_persistence::TenantId;
use helios_persistence::core::{FileTokenError, FileTokenProvider, SubmitInputFetcher};
use helios_rest::bulk_submit_fetcher::HttpSubmitInputFetcher;
use serde_json::json;
use wiremock::matchers::{any, header};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A token source that withholds its token from every destination, as the
/// origin policy does for a file host the operator did not name, and records
/// the URLs it was asked about.
#[derive(Default)]
struct WithholdingProvider {
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl FileTokenProvider for WithholdingProvider {
    async fn token(
        &self,
        _tenant: &TenantId,
        _owner: Option<&str>,
        _oauth_metadata_urls: &[String],
        _scope: &str,
        destination: &str,
    ) -> Result<String, FileTokenError> {
        self.asked.lock().unwrap().push(destination.to_string());
        // `scheme://host:port`, the origin of the URLs this test asks for.
        let origin = destination.split('/').take(3).collect::<Vec<_>>().join("/");
        Err(FileTokenError::UntrustedDestination {
            destination: origin,
            token_origin: "http://idp.invalid".to_string(),
        })
    }
}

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
    // What a proxy answers for a host it cannot reach.
    Mock::given(header("x-case", "unreachable"))
        .respond_with(ResponseTemplate::new(502))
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

    // A name that resolves to loopback is refused before the proxy sees it,
    // and the submitter is not told why.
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
    assert!(!error.contains("permitted destination"), "{error}");
    assert!(error.contains("the reason is in the server log"), "{error}");
    // The submitter wrote a literal address, so that refusal says why.
    let error = fetcher
        .fetch_manifest(
            &tenant,
            None,
            "http://127.0.0.1:1/manifest.json",
            &[],
            &[],
            None,
        )
        .await
        .expect_err("a literal loopback address is refused")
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

    // A name that resolves inward reads like a name the proxy cannot reach.
    const INWARD: &str = "localhost";
    const UNREACHABLE: &str = "provider.invalid";
    let unreachable = [("X-Case".to_string(), "unreachable".to_string())];
    let mut manifests = Vec::new();
    let mut files = Vec::new();
    for host in [INWARD, UNREACHABLE] {
        let manifest = fetcher
            .fetch_manifest(
                &tenant,
                None,
                &format!("http://{host}:1/manifest.json?sig=secret123"),
                &unreachable,
                &[],
                None,
            )
            .await
            .expect_err("the manifest is not fetched")
            .to_string();
        let file = match fetcher
            .open_file_stream(
                &tenant,
                None,
                &format!("http://{host}:1/file.ndjson?sig=secret123"),
                &unreachable,
                false,
                &[],
                None,
            )
            .await
        {
            Ok(_) => panic!("the file is not fetched"),
            Err(error) => error.to_string(),
        };
        for error in [&manifest, &file] {
            assert!(!error.contains("permitted destination"), "{error}");
            assert!(!error.contains("secret123"), "{error}");
            assert!(error.contains("the reason is in the server log"), "{error}");
        }
        manifests.push(receipt_without_host(&manifest, host));
        files.push(receipt_without_host(&file, host));
    }
    assert_eq!(manifests[0], manifests[1]);
    assert_eq!(files[0], files[1]);

    // A file refused for its key reads the same for both names (#3807).
    let unusable_key = json!({"coding": {"code": "jwe"}, "value": "not a key!"});
    let mut refused_keys = Vec::new();
    for host in [INWARD, UNREACHABLE] {
        let error = match fetcher
            .open_file_stream(
                &tenant,
                None,
                &format!("http://{host}:1/file.ndjson?sig=secret123"),
                &unreachable,
                false,
                &[],
                Some(&unusable_key),
            )
            .await
        {
            Ok(_) => panic!("the file is not fetched"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("fileEncryptionKey.value"), "{error}");
        assert!(!error.contains("secret123"), "{error}");
        refused_keys.push(error);
    }
    assert_eq!(refused_keys[0], refused_keys[1]);

    // So does a request whose token is withheld from its destination: the
    // token source is asked about both names, and its refusal is what the
    // submitter reads.
    let provider = Arc::new(WithholdingProvider::default());
    let with_tokens = HttpSubmitInputFetcher::new(
        Some(provider.clone() as Arc<dyn FileTokenProvider>),
        "system/*.rs".to_string(),
    );
    let metadata = ["http://idp.invalid/.well-known/smart-configuration".to_string()];
    let mut manifests = Vec::new();
    let mut files = Vec::new();
    for host in [INWARD, UNREACHABLE] {
        let manifest = with_tokens
            .fetch_manifest(
                &tenant,
                None,
                &format!("http://{host}:1/manifest.json?sig=secret123"),
                &unreachable,
                &metadata,
                None,
            )
            .await
            .expect_err("the manifest is not fetched")
            .to_string();
        let file = match with_tokens
            .open_file_stream(
                &tenant,
                None,
                &format!("http://{host}:1/file.ndjson?sig=secret123"),
                &unreachable,
                true,
                &metadata,
                None,
            )
            .await
        {
            Ok(_) => panic!("the file is not fetched"),
            Err(error) => error.to_string(),
        };
        for error in [&manifest, &file] {
            assert!(error.contains("the token is withheld from"), "{error}");
            assert!(!error.contains("secret123"), "{error}");
        }
        manifests.push(receipt_without_host(&manifest, host));
        files.push(receipt_without_host(&file, host));
    }
    assert_eq!(manifests[0], manifests[1]);
    assert_eq!(files[0], files[1]);
    assert_eq!(
        *provider.asked.lock().unwrap(),
        [
            "http://localhost:1/manifest.json?sig=secret123",
            "http://localhost:1/file.ndjson?sig=secret123",
            "http://provider.invalid:1/manifest.json?sig=secret123",
            "http://provider.invalid:1/file.ndjson?sig=secret123",
        ]
    );

    let hosts = hosts_asked_for(&proxy).await;
    assert!(
        hosts.iter().all(|host| host == "provider.invalid"),
        "{hosts:?}"
    );
}

/// The receipt of a failed fetch with the host name taken out, so two hosts
/// can be compared.
fn receipt_without_host(error: &str, host: &str) -> String {
    assert!(error.contains(host), "{error}");
    error.replace(host, "HOST")
}
