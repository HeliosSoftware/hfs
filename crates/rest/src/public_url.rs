//! Construction of public URLs advertised by the REST API.

use url::{Host, Url};

use helios_persistence::types::SearchBundle;

use crate::middleware::allowed_hosts::AllowedHosts;

/// A validated public base URL.
///
/// Path components are appended through [`Url::path_segments_mut`] so tenant,
/// resource type, and resource id values cannot change the configured path
/// structure.
#[derive(Clone, Debug)]
pub(crate) struct PublicUrl {
    url: Url,
    normalized: String,
}

pub(crate) fn rewrite_bundle_full_urls(
    bundle: &mut SearchBundle,
    mut public_url: impl FnMut(&str, &str) -> String,
) {
    for entry in &mut bundle.entry {
        let Some(resource) = entry.resource.as_ref() else {
            continue;
        };
        let Some(resource_type) = resource
            .get("resourceType")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let Some(id) = resource.get("id").and_then(|value| value.as_str()) else {
            continue;
        };
        entry.full_url = Some(public_url(resource_type, id));
    }
}

impl PublicUrl {
    /// Parses and normalizes a configured public base URL.
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let authority = value
            .split_once("://")
            .map(|(_, authority)| authority)
            .ok_or_else(|| "HFS_BASE_URL must be an absolute URL".to_string())?;
        if authority.is_empty() || authority.starts_with('/') {
            return Err("HFS_BASE_URL must include a host".to_string());
        }
        if authority
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| authority.contains('@'))
        {
            return Err("HFS_BASE_URL must not include user information".to_string());
        }
        let mut url = Url::parse(value).map_err(|error| match error {
            url::ParseError::EmptyHost => "HFS_BASE_URL must include a host".to_string(),
            _ => format!("HFS_BASE_URL must be an absolute URL: {error}"),
        })?;

        if !matches!(url.scheme(), "http" | "https") {
            return Err("HFS_BASE_URL must use the http or https scheme".to_string());
        }
        if url.query().is_some() {
            return Err("HFS_BASE_URL must not include a query string".to_string());
        }
        if url.fragment().is_some() {
            return Err("HFS_BASE_URL must not include a fragment".to_string());
        }

        let trimmed_path = url.path().trim_end_matches('/').to_string();
        url.set_path(&trimmed_path);
        let normalized = url.as_str().trim_end_matches('/').to_string();

        Ok(Self { url, normalized })
    }

    /// Returns the normalized base without a trailing slash.
    pub(crate) fn as_str(&self) -> &str {
        &self.normalized
    }

    /// Returns a URL with the supplied path segments appended to this base.
    pub(crate) fn with_segments<I, T>(&self, segments: I) -> String
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        let mut url = self.url.clone();
        {
            let mut path = url
                .path_segments_mut()
                .expect("validated HTTP URLs can hold path segments");
            path.pop_if_empty();
            for segment in segments {
                path.push(segment.as_ref());
            }
        }
        url.to_string().trim_end_matches('/').to_string()
    }

    /// Returns a URL with path segments and an already encoded query string.
    pub(crate) fn with_segments_and_query<I, T>(&self, segments: I, query: &str) -> String
    where
        I: IntoIterator<Item = T>,
        T: AsRef<str>,
    {
        let value = self.with_segments(segments);
        if query.is_empty() {
            return value;
        }
        let mut url = Url::parse(&value).expect("URL was built from a validated public base");
        url.set_query(Some(query));
        url.to_string()
    }

    /// This base on `scheme://authority`, keeping its path. `None` when the
    /// result is not a valid public base.
    pub(crate) fn with_origin(&self, scheme: &str, authority: &str) -> Option<Self> {
        if !matches!(scheme, "http" | "https")
            || authority.is_empty()
            || authority.contains(['/', '?', '#', '@', '\\', ' '])
        {
            return None;
        }
        Self::parse(&format!("{scheme}://{authority}{}", self.url.path())).ok()
    }

    /// The base a client used for this request, or `None` to keep this one.
    ///
    /// The host is the `Host` header and the scheme is this base's. Only when
    /// `forwarded` is set (the connection comes from a proxy listed in
    /// `HFS_TRUSTED_PROXIES`) do `X-Forwarded-Proto`, `-Host` and `-Port`
    /// replace them, so a client cannot choose the address in its links by
    /// sending those headers itself.
    ///
    /// Either way the host must be one `link_hosts` allows; a host the server
    /// does not answer to never reaches a link.
    pub(crate) fn for_request(
        &self,
        headers: &axum::http::HeaderMap,
        forwarded: bool,
        link_hosts: &AllowedHosts,
    ) -> Option<Self> {
        let first = |name: &str| {
            headers
                .get(name)?
                .to_str()
                .ok()?
                .split(',')
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let forwarded_header = |name: &str| if forwarded { first(name) } else { None };
        let scheme = forwarded_header("x-forwarded-proto")
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| self.url.scheme().to_string());
        let mut authority = forwarded_header("x-forwarded-host")
            .or_else(|| first("host"))?
            .to_string();
        if let Some(port) = forwarded_header("x-forwarded-port") {
            let has_port = authority
                .rsplit_once(':')
                .is_some_and(|(_, p)| !p.ends_with(']'));
            if !has_port && port.bytes().all(|b| b.is_ascii_digit()) {
                authority = format!("{authority}:{port}");
            }
        }
        if !link_hosts.allows(&authority) {
            return None;
        }
        self.with_origin(&scheme, &authority)
    }

    /// Returns whether the advertised host resolves syntactically to loopback.
    pub(crate) fn is_loopback(&self) -> bool {
        self.url.host().is_some_and(|host| match host {
            Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
            Host::Ipv4(address) => address.is_loopback(),
            Host::Ipv6(address) => address.is_loopback(),
        })
    }

    /// Returns the effective port, including the scheme default.
    pub(crate) fn port_or_known_default(&self) -> Option<u16> {
        self.url.port_or_known_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_persistence::types::BundleEntry;
    use serde_json::json;

    fn headers(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
            .collect()
    }

    fn any_host() -> AllowedHosts {
        AllowedHosts::new("127.0.0.1", "*", None)
    }

    #[test]
    fn request_base_comes_from_the_host_and_keeps_the_path() {
        let base = PublicUrl::parse("http://hfs.ns.svc.cluster.local:8080/fhir").unwrap();
        let url = base
            .for_request(&headers(&[("host", "localhost:8093")]), false, &any_host())
            .unwrap();
        assert_eq!(url.as_str(), "http://localhost:8093/fhir");
        assert_eq!(
            url.with_segments(["Patient", "p1"]),
            "http://localhost:8093/fhir/Patient/p1"
        );
    }

    #[test]
    fn request_base_prefers_forwarded_headers_from_a_trusted_proxy() {
        let base = PublicUrl::parse("http://hfs:8080").unwrap();
        let url = base
            .for_request(
                &headers(&[
                    ("host", "hfs:8080"),
                    ("x-forwarded-proto", "HTTPS, http"),
                    ("x-forwarded-host", "fhir.example.org, proxy"),
                    ("x-forwarded-port", "8443"),
                ]),
                true,
                &any_host(),
            )
            .unwrap();
        assert_eq!(url.as_str(), "https://fhir.example.org:8443");
        let url = base
            .for_request(
                &headers(&[
                    ("x-forwarded-host", "fhir.example.org:9000"),
                    ("x-forwarded-port", "8443"),
                ]),
                true,
                &any_host(),
            )
            .unwrap();
        assert_eq!(url.as_str(), "http://fhir.example.org:9000");
        let url = base
            .for_request(&headers(&[("host", "[::1]:8093")]), false, &any_host())
            .unwrap();
        assert_eq!(url.as_str(), "http://[::1]:8093");
    }

    #[test]
    fn request_base_ignores_forwarded_headers_from_any_other_peer() {
        let base = PublicUrl::parse("http://hfs:8080").unwrap();
        let url = base
            .for_request(
                &headers(&[
                    ("host", "localhost:8093"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "evil.test"),
                    ("x-forwarded-port", "8443"),
                ]),
                false,
                &any_host(),
            )
            .unwrap();
        assert_eq!(url.as_str(), "http://localhost:8093");
        assert!(
            base.for_request(
                &headers(&[("x-forwarded-host", "evil.test")]),
                false,
                &any_host()
            )
            .is_none()
        );
    }

    #[test]
    fn request_base_is_limited_to_the_hosts_the_server_answers_to() {
        let base = PublicUrl::parse("http://hfs.ns.svc.cluster.local:8080/fhir").unwrap();
        // The list for links is in force on every bind, listed names or not.
        for listed in ["", "fhir.example.org"] {
            let hosts = AllowedHosts::new("127.0.0.1", listed, Some(base.as_str()));
            for (name, value, forwarded) in [
                ("host", "evil.test", false),
                ("host", "10.0.0.5:8080", false),
                ("x-forwarded-host", "evil.test", true),
            ] {
                assert!(
                    base.for_request(&headers(&[(name, value)]), forwarded, &hosts)
                        .is_none(),
                    "{name}: {value} with {listed:?}"
                );
            }
            for host in ["localhost:8093", "hfs.ns.svc.cluster.local:8080"] {
                assert!(
                    base.for_request(&headers(&[("host", host)]), false, &hosts)
                        .is_some(),
                    "{host} with {listed:?}"
                );
            }
        }
        let hosts = AllowedHosts::new("127.0.0.1", "fhir.example.org", Some(base.as_str()));
        let url = base
            .for_request(
                &headers(&[("x-forwarded-host", "fhir.example.org")]),
                true,
                &hosts,
            )
            .unwrap();
        assert_eq!(url.as_str(), "http://fhir.example.org/fhir");
    }

    #[test]
    fn request_base_rejects_what_is_not_a_plain_host() {
        let base = PublicUrl::parse("http://hfs:8080/fhir").unwrap();
        for bad in [
            &[("host", "evil.test/x")][..],
            &[("host", "user@evil.test")],
            &[("host", "a b")],
            &[("host", "")],
            &[("host", "ok.test"), ("x-forwarded-proto", "ftp")],
            &[],
        ] {
            assert!(
                base.for_request(&headers(bad), true, &any_host()).is_none(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn preserves_prefix_and_encodes_appended_segments() {
        let base = PublicUrl::parse("https://example.test/fhir/").unwrap();
        assert_eq!(base.as_str(), "https://example.test/fhir");
        assert_eq!(
            base.with_segments(["tenant with space", "Patient", "a/b"]),
            "https://example.test/fhir/tenant%20with%20space/Patient/a%2Fb"
        );

        let encoded_prefix = PublicUrl::parse("https://example.test/fhir%20api/").unwrap();
        assert_eq!(
            encoded_prefix.with_segments(["Patient"]),
            "https://example.test/fhir%20api/Patient"
        );
    }

    #[test]
    fn recognizes_loopback_host_forms() {
        for value in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(PublicUrl::parse(value).unwrap().is_loopback(), "{value}");
        }
        assert!(
            !PublicUrl::parse("https://fhir.example.test")
                .unwrap()
                .is_loopback()
        );
    }

    #[test]
    fn rejects_an_absolute_http_url_without_a_host() {
        assert_eq!(
            PublicUrl::parse("http://?tenant=acme").unwrap_err(),
            "HFS_BASE_URL must include a host"
        );
    }

    #[test]
    fn rejects_user_information() {
        assert_eq!(
            PublicUrl::parse("https://user:password@example.test/fhir").unwrap_err(),
            "HFS_BASE_URL must not include user information"
        );
    }

    #[test]
    fn rewrites_only_entries_with_a_resource_type_and_id() {
        let mut bundle = SearchBundle::new()
            .with_entry(BundleEntry {
                full_url: Some("unchanged-empty".to_string()),
                resource: None,
                search: None,
            })
            .with_entry(BundleEntry::match_entry(
                "unchanged-type",
                json!({"id": "patient-1"}),
            ))
            .with_entry(BundleEntry::match_entry(
                "unchanged-id",
                json!({"resourceType": "Patient"}),
            ))
            .with_entry(BundleEntry::match_entry(
                "old",
                json!({"resourceType": "Patient", "id": "patient-1"}),
            ));

        rewrite_bundle_full_urls(&mut bundle, |resource_type, id| {
            format!("https://public.example/fhir/{resource_type}/{id}")
        });

        assert_eq!(bundle.entry[0].full_url.as_deref(), Some("unchanged-empty"));
        assert_eq!(bundle.entry[1].full_url.as_deref(), Some("unchanged-type"));
        assert_eq!(bundle.entry[2].full_url.as_deref(), Some("unchanged-id"));
        assert_eq!(
            bundle.entry[3].full_url.as_deref(),
            Some("https://public.example/fhir/Patient/patient-1")
        );
    }
}
