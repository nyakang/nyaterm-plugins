//! Fingerprints match browser/OS certificate viewers, independent of PEM wrapping.
use base64::Engine;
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
