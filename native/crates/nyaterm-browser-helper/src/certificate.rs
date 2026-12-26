//! Fingerprints match browser/OS certificate viewers, independent of PEM wrapping.
use base64::Engine;
#[cfg(any(target_os = "linux", test))]
use nyaterm_native_protocol::browser::policy::Origin;
use sha2::{Digest, Sha256};

pub fn fingerprint(pem: &str) -> Option<String> {
    let body = pem
        .trim()
        .strip_prefix("-----BEGIN CERTIFICATE-----")?
        .strip_suffix("-----END CERTIFICATE-----")?;
    let encoded: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    if der.is_empty() {
        return None;
    }
    Some(
        Sha256::digest(&der)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use crate::certificate::fingerprint;
    #[test]
    fn fingerprint_hashes_decoded_bytes_and_ignores_pem_line_wrapping() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for body in ["YWJj", "YW\r\nJj"] {
            let pem = format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n");
            assert_eq!(fingerprint(&pem).as_deref(), Some(expected));
        }
        assert!(fingerprint("-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----").is_none());
        assert!(fingerprint("-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----").is_none());
        assert!(fingerprint("YWJj").is_none());
    }
}

/// What a host should do with one `load-failed-with-tls-errors` report.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TlsFailure {
    /// Retry with a host exception the engine keeps for this helper session.
    Allow { host: String },
    /// Fail the load and report the presented certificate for approval.
    Reject { origin: String, fingerprint: String },
    /// Fail the load without offering anything the user could approve.
    Closed,
}

/// Classifies a TLS failure into an origin-scoped decision.
///
/// `server_trust` must be true only when the engine reported trust flags for
/// the *server* certificate. Proxy authentication, client-certificate failures
/// and an unreadable presentation stay [`TlsFailure::Closed`], because no
/// approval the application can offer would ever release them.
///
/// A missing fingerprint also fails closed: the application has nothing to
/// compare a later `TrustCertificate` against and the user nothing to inspect.
#[cfg(any(target_os = "linux", test))]
pub fn classify_tls_failure(
    failing_uri: &str,
    fingerprint: Option<&str>,
    server_trust: bool,
    allow_invalid_certificates: bool,
    saved_origin: Option<&Origin>,
    trusted: bool,
) -> TlsFailure {
    let Some(fingerprint) = fingerprint else {
        return TlsFailure::Closed;
    };
    if !server_trust || fingerprint.is_empty() {
        return TlsFailure::Closed;
    }
    let Some(target) = Origin::parse(failing_uri) else {
        return TlsFailure::Closed;
    };
    // Origin is also used for ordinary HTTP navigation. Only TLS origins
    // can receive a session certificate decision.
    if !target.as_str().starts_with("https://") {
        return TlsFailure::Closed;
    }
    // The connection switch covers the saved destination only; a redirect or a
    // subresource pointing at another host still fails closed. A trusted
    // certificate covers the origin the user actually approved.
    let switched =
        allow_invalid_certificates && saved_origin.is_some_and(|saved| saved.allows(failing_uri));
    if trusted || switched {
        // `Origin::parse` above already required a URL with a host; the
        // fallback only keeps the host closed if that ever stops holding.
        return match exception_host(failing_uri) {
            Some(host) => TlsFailure::Allow { host },
            None => TlsFailure::Closed,
        };
    }
    TlsFailure::Reject {
        origin: target.as_str().to_string(),
        fingerprint: fingerprint.to_string(),
    }
}

/// The host the engine's exception API expects: a DNS name or a bare address,
/// never the bracketed IPv6 serialization a URL carries.
#[cfg(any(target_os = "linux", test))]
fn exception_host(uri: &str) -> Option<String> {
    match url::Url::parse(uri).ok()?.host()? {
        url::Host::Domain(host) => Some(host.to_string()),
        url::Host::Ipv4(address) => Some(address.to_string()),
        url::Host::Ipv6(address) => Some(address.to_string()),
    }
}

/// WebView2 caches certificate decisions by hostname, without the port. Keep
/// each TLS hostname on one port per helper so that cache cannot broaden a
/// decision. A different port requires a separate tab/profile.
#[derive(Default)]
pub struct TlsPortPolicy(std::collections::BTreeMap<String, u16>);
impl TlsPortPolicy {
    pub fn admit(&mut self, target: &str) -> bool {
        let Ok(url) = url::Url::parse(target) else {
            return false;
        };
        if !matches!(url.scheme(), "https" | "wss") {
            return true;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        let port = url.port_or_known_default().unwrap_or(443);
        if let Some(previous) = self.0.get(host) {
            return *previous == port;
        }
        if self.0.len() >= 1024 {
            return false;
        }
        self.0.insert(host.into(), port);
        true
    }
}

#[cfg(test)]
mod tls_failure_tests {
    use super::{TlsFailure, classify_tls_failure};
    use nyaterm_native_protocol::browser::policy::Origin;

    fn saved() -> Origin {
        Origin::parse("https://device.test:8443/admin").expect("origin")
    }

    #[test]
    fn a_certificate_the_host_cannot_describe_fails_closed() {
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/",
                Some(""),
                true,
                true,
                Some(&saved()),
                true
            ),
            TlsFailure::Closed
        );
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/",
                None,
                true,
                true,
                Some(&saved()),
                true,
            ),
            TlsFailure::Closed
        );
    }

    #[test]
    fn failures_that_are_not_a_server_trust_error_fail_closed() {
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/",
                Some("a"),
                false,
                true,
                Some(&saved()),
                true,
            ),
            TlsFailure::Closed
        );
    }

    #[test]
    fn an_unparsable_failing_uri_fails_closed() {
        for uri in [
            "",
            "http://device.test:8443/",
            "file:///tmp/page",
            "https://user:pass@device.test/",
        ] {
            assert_eq!(
                classify_tls_failure(uri, Some("a"), true, true, Some(&saved()), true),
                TlsFailure::Closed
            );
        }
    }

    #[test]
    fn the_connection_switch_releases_only_its_saved_origin() {
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/login",
                Some("a"),
                true,
                true,
                Some(&saved()),
                false,
            ),
            TlsFailure::Allow {
                host: "device.test".into()
            }
        );
        // Another port or host stays a rejection the user may approve.
        for uri in [
            "https://device.test/",
            "https://device.test:9443/",
            "https://other.test:8443/",
        ] {
            assert!(matches!(
                classify_tls_failure(uri, Some("a"), true, true, Some(&saved()), false),
                TlsFailure::Reject { .. }
            ));
        }
        // Without the switch the same failure is only an approval offer.
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/",
                Some("a"),
                true,
                false,
                Some(&saved()),
                false,
            ),
            TlsFailure::Reject {
                origin: "https://device.test:8443".into(),
                fingerprint: "a".into()
            }
        );
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/",
                Some("a"),
                true,
                true,
                None,
                false,
            ),
            TlsFailure::Reject {
                origin: "https://device.test:8443".into(),
                fingerprint: "a".into()
            }
        );
    }

    #[test]
    fn an_approved_certificate_is_released_for_its_own_origin_only() {
        assert_eq!(
            classify_tls_failure(
                "https://device.test:8443/",
                Some("a"),
                true,
                false,
                Some(&saved()),
                true,
            ),
            TlsFailure::Allow {
                host: "device.test".into()
            }
        );
    }

    #[test]
    fn exceptions_name_hosts_the_way_the_engine_expects() {
        assert_eq!(
            classify_tls_failure("https://[::1]:8443/", Some("a"), true, true, None, true),
            TlsFailure::Allow { host: "::1".into() }
        );
        assert_eq!(
            classify_tls_failure("https://127.0.0.1:8443/", Some("a"), true, true, None, true),
            TlsFailure::Allow {
                host: "127.0.0.1".into()
            }
        );
    }
}

#[cfg(test)]
mod port_tests {
    use crate::certificate::TlsPortPolicy;
    #[test]
    fn tls_cache_host_cannot_expand_to_another_port_or_websocket_endpoint() {
        let mut policy = TlsPortPolicy::default();
        assert!(policy.admit("https://Device.test/"));
        assert!(policy.admit("https://device.test:443/path"));
        assert!(policy.admit("wss://device.test/socket"));
        assert!(!policy.admit("https://device.test:8443/"));
        assert!(!policy.admit("wss://device.test:8443/socket"));
        assert!(policy.admit("https://other.test:8443/"));
        assert!(policy.admit("http://device.test:8080/"));
        assert!(TlsPortPolicy::default().admit("https://device.test:8443/"));
    }
}
