//! Authorization is bound to the saved destination, never to navigation history.
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin(String);

impl Origin {
    pub fn parse(input: &str) -> Option<Self> {
        let url = Url::parse(input).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        Some(Self(url.origin().ascii_serialization()))
    }

    pub fn allows(&self, target: &str) -> bool {
        Self::parse(target).as_ref() == Some(self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Only origin information may enter diagnostics; paths and queries are private.
pub fn diagnostic_origin(input: &str) -> String {
    Origin::parse(input)
        .map(|origin| origin.0)
        .unwrap_or_else(|| "<invalid origin>".into())
}

/// A single proxy endpoint, never an arbitrary Chromium command-line fragment.
pub fn proxy_endpoint(input: &str) -> Option<String> {
    if input
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\"' | '\\' | ';'))
    {
        return None;
    }
    let url = Url::parse(input).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "socks4" | "socks5")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
        || url.port_or_known_default() == Some(0)
    {
        return None;
    }
    Some(url.as_str().trim_end_matches('/').to_owned())
}

/// A proxy endpoint in the dialect WebKitGTK's `NetworkProxySettings` speaks.
///
/// Chromium understands the versioned `socks5://` and `socks4://` schemes, but
/// WebKitGTK only recognizes `socks://` and treats it as covering socks5,
/// socks4a and socks4. Passing a Chromium URI straight through makes a SOCKS
/// proxy silently inactive on Linux, so the helper converts it here. The input
/// still goes through `proxy_endpoint` first: no credentials, switches or
/// bypass lists can reach the GIO/GTK layer.
pub fn webkit_proxy_uri(input: &str) -> Option<String> {
    let endpoint = proxy_endpoint(input)?;
    let (scheme, rest) = endpoint.split_once("://")?;
    let scheme = match scheme {
        "socks4" | "socks5" => "socks",
        other => other,
    };
    Some(format!("{scheme}://{rest}"))
}

#[cfg(test)]
mod tests {
    use super::{Origin, diagnostic_origin, proxy_endpoint, webkit_proxy_uri};

    #[test]
    fn authorization_uses_scheme_host_and_effective_port() {
        let saved = Origin::parse("https://Device.test/admin").unwrap();
        assert!(saved.allows("https://device.test:443/login?token=private"));
        for target in [
            "http://device.test/",
            "https://device.test:8443/",
            "https://other.test/",
            "https://user:pass@device.test/",
            "file:///tmp/page",
        ] {
            assert!(!saved.allows(target));
        }
    }

    #[test]
    fn proxy_rejects_credentials_switch_injection_and_bypass_lists() {
        for value in [
            "http://proxy:8080 --no-sandbox",
            "http://u:p@proxy:8080",
            "http://proxy:8080;direct://",
            "file:///tmp/proxy",
            "http://proxy:0",
            "http://proxy/path",
        ] {
            assert!(proxy_endpoint(value).is_none());
        }
        assert_eq!(
            proxy_endpoint("socks5://[::1]:1080"),
            Some("socks5://[::1]:1080".into())
        );
    }

    #[test]
    fn webkit_gets_the_socks_scheme_both_engines_can_agree_on() {
        assert_eq!(
            webkit_proxy_uri("socks5://127.0.0.1:1080"),
            Some("socks://127.0.0.1:1080".into())
        );
        assert_eq!(
            webkit_proxy_uri("socks4://proxy.internal:1080"),
            Some("socks://proxy.internal:1080".into())
        );
        assert_eq!(
            webkit_proxy_uri("socks5://[::1]:1080"),
            Some("socks://[::1]:1080".into())
        );
        assert_eq!(
            webkit_proxy_uri("http://proxy.internal:8080"),
            Some("http://proxy.internal:8080".into())
        );
        assert_eq!(
            webkit_proxy_uri("https://proxy.internal:8443"),
            Some("https://proxy.internal:8443".into())
        );
        // The conversion never relaxes the injection checks.
        assert!(webkit_proxy_uri("socks5://u:p@proxy:1080").is_none());
        assert!(webkit_proxy_uri("http://proxy:8080 --no-sandbox").is_none());
    }
    #[test]
    fn logs_never_contain_url_secrets() {
        assert_eq!(
            diagnostic_origin("https://device.test/private?token=secret#secret"),
            "https://device.test"
        );
        assert_eq!(
            diagnostic_origin("https://user:secret@device.test/"),
            "<invalid origin>"
        );
    }
}

/// One helper session's temporary certificate decision. It cannot authorize a
/// certificate that was never presented to the user in this session.
#[derive(Default)]
pub struct CertificatePolicy {
    rejected: Option<(String, String)>,
    accepted: Option<(String, String)>,
}
impl CertificatePolicy {
    pub fn reject(&mut self, origin: String, fingerprint: String) {
        self.rejected = Some((origin, fingerprint));
    }
    pub fn approve(&mut self, origin: String, fingerprint: String) -> bool {
        let requested = (origin, fingerprint);
        if self.rejected.as_ref() != Some(&requested) {
            return false;
        }
        self.accepted = Some(requested);
        true
    }
    pub fn allows(&self, origin: &str, fingerprint: &str) -> bool {
        self.accepted
            .as_ref()
            .is_some_and(|(saved_origin, saved_fingerprint)| {
                saved_origin == origin && saved_fingerprint == fingerprint
            })
    }
}
#[cfg(test)]
mod certificate_tests {
    use super::CertificatePolicy;
    #[test]
    fn acceptance_is_bound_to_presented_certificate_origin_and_session() {
        let mut policy = CertificatePolicy::default();
        assert!(!policy.approve("https://device.test".into(), "a".into()));
        policy.reject("https://device.test".into(), "a".into());
        assert!(!policy.approve("https://device.test:8443".into(), "a".into()));
        assert!(!policy.approve("https://device.test".into(), "b".into()));
        assert!(policy.approve("https://device.test".into(), "a".into()));
        assert!(policy.allows("https://device.test", "a"));
        assert!(!policy.allows("https://device.test", "b"));
        assert!(!policy.allows("https://other.test", "a"));
        assert!(!CertificatePolicy::default().allows("https://device.test", "a"));
    }
}
