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
