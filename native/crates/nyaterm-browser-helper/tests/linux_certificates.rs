//! Real WebKitGTK certificate policy against a self-signed loopback server.
//!
//! The host may only release a failure the user can scope: the saved
//! connection origin when the connection switch is on, or a certificate this
//! tab approved. Everything else — another host, a redirect, another TLS port,
//! a mismatched fingerprint — must stay failed. These tests need GTK/X11 and
//! WebKitGTK; the browser workflow runs them under D-Bus/Xvfb.

#![cfg(target_os = "linux")]

mod support;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use nyaterm_native_protocol::browser::{
    BrowserCommand, BrowserEvent, PROTOCOL_VERSION, PhysicalRect, capability,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// Self-signed `CN=nyaterm-browser-test`, valid for `127.0.0.1` and
/// `localhost` only. A private key in the test tree is harmless: the
/// certificate is not trusted anywhere and the key is deliberately public.
const CERTIFICATE_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIB1zCCAXygAwIBAgIUK7XBfEwrETDQU9uSihCFt9ub940wCgYIKoZIzj0EAwIw
HzEdMBsGA1UEAwwUbnlhdGVybS1icm93c2VyLXRlc3QwHhcNMjYxMjE2MTE1MTQ1
WhcNMzYxMjEzMTE1MTQ1WjAfMR0wGwYDVQQDDBRueWF0ZXJtLWJyb3dzZXItdGVz
dDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABFMhQ5NVhzwk4qJdlYqWqzs7Ehvu
ry4Xxtd6KZs5REgrS8Nbxh972WiCoa9sWWKQgWiaGC5bMJUwJ8m91G994RmjgZUw
gZIwHQYDVR0OBBYEFNcgfMdxN96s8FNnvmRIMLnccMW8MB8GA1UdIwQYMBaAFNcg
fMdxN96s8FNnvmRIMLnccMW8MBoGA1UdEQQTMBGHBH8AAAGCCWxvY2FsaG9zdDAP
BgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIChDATBgNVHSUEDDAKBggrBgEF
BQcDATAKBggqhkjOPQQDAgNJADBGAiEAhj+0Z9firhL9k2CtaMITSSeKVD83Dwll
3PteyVYA2kQCIQCdDbeRJ/2q75LzNUcPoIh9Us4mYwBsb7rBB3mD83JTYQ==
-----END CERTIFICATE-----
";

const PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgWzVblVYs75lh456F
T2KCnOtbBmMI9N8ynwx0C4aEd4ShRANCAARTIUOTVYc8JOKiXZWKlqs7OxIb7q8u
F8bXeimbOURIK0vDW8Yfe9logqGvbFlikIFomhguWzCVMCfJvdRvfeEZ
-----END PRIVATE KEY-----
";

/// SHA-256 of the DER above, in the lowercase form the protocol reports.
const CERTIFICATE_SHA256: &str = "49c69ab13641630d2d61cf29dc590d2d09ab757a199289ec20f913a19c25942d";

const PAGE_TITLE: &str = "certificate probe";

fn pem_der(pem: &str) -> Vec<u8> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .expect("pem body is base64")
}

fn server_config() -> Arc<ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certificate = CertificateDer::from(pem_der(CERTIFICATE_PEM));
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pem_der(PRIVATE_KEY_PEM)));
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the default protocol versions are supported")
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .expect("the fixture certificate and key match");
    Arc::new(config)
}

fn page() -> String {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{PAGE_TITLE}</title>\
         </head><body><h1>certificate probe</h1></body></html>"
    );
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect(location: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

/// A self-signed HTTPS server that counts the HTTP requests it completes, so a
/// rejected handshake is distinguishable from a released one.
struct CertificateServer {
    /// `https://host:port`, the origin the helper sees.
    url: String,
    requests: Arc<AtomicUsize>,
    _guard: support::Server,
}

fn certificate_server(
    host: &str,
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
) -> CertificateServer {
    let listener = TcpListener::bind(format!("{host}:0")).expect("bind a loopback port");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("local address").port();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let config = server_config();
    let reply = Arc::new(reply);
    let handle = thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) {
            let Ok((stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            let config = config.clone();
            let reply = reply.clone();
            let counter = counter.clone();
            thread::spawn(move || {
                let Ok(connection) = rustls::ServerConnection::new(config) else {
                    return;
                };
                let mut stream = rustls::StreamOwned::new(connection, stream);
                let _ = stream.sock.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = stream.sock.set_write_timeout(Some(Duration::from_secs(10)));
                let mut request = [0u8; 8192];
                // A refused certificate aborts the handshake here.
                let Ok(count) = stream.read(&mut request) else {
                    return;
                };
                if count == 0 {
                    return;
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let response = reply(&String::from_utf8_lossy(&request[..count]));
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            });
        }
    });
    CertificateServer {
        url: format!("https://{host}:{port}"),
        requests,
        _guard: support::Server {
            stop,
            handle: Some(handle),
        },
    }
}

impl CertificateServer {
    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// The helper plus everything it has reported so far.
struct Probe {
    helper: support::Helper,
    events: Vec<BrowserEvent>,
}

impl Probe {
    fn spawn(profile: &str, allow_invalid_certificates: bool) -> Self {
        let extra: &[&str] = if allow_invalid_certificates {
            &["--allow-invalid-certificates"]
        } else {
            &[]
        };
        let helper = support::Helper::spawn_with(
            Path::new(env!("CARGO_BIN_EXE_nyaterm-browser-helper")),
            profile,
            0,
            extra,
        );
        Self {
            helper,
            events: Vec::new(),
        }
    }

    fn send(&self, command: BrowserCommand) {
        self.helper.send(command).expect("send a command");
    }

    fn initialize(&self, url: &str, origin_url: &str) {
        self.send(BrowserCommand::Initialize {
            protocol: PROTOCOL_VERSION,
            url: url.to_string(),
            origin_url: origin_url.to_string(),
            rect: PhysicalRect::new(0, 0, 800, 600),
            scale_milli: 1000,
        });
    }

    fn pump(&mut self) {
        self.events.extend(self.helper.drain_events());
    }

    fn wait_for(
        &mut self,
        timeout: Duration,
        mut predicate: impl FnMut(&BrowserEvent) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            if let Some(BrowserEvent::Fatal { code, message }) = self
                .events
                .iter()
                .find(|event| matches!(event, BrowserEvent::Fatal { .. }))
            {
                panic!("helper failed: {code}: {message}");
            }
            if self.events.iter().any(&mut predicate) {
                return true;
            }
            assert!(
                !self.helper.is_closed(),
                "helper exited while waiting for a certificate test event"
            );
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    /// Keeps collecting for a fixed window: used to prove an event never comes.
    fn observe(&mut self, window: Duration) {
        let deadline = Instant::now() + window;
        while Instant::now() < deadline {
            self.pump();
            thread::sleep(Duration::from_millis(25));
        }
        self.pump();
    }

    fn rejection(&self) -> Option<(String, String)> {
        self.events.iter().find_map(|event| match event {
            BrowserEvent::CertificateRejected {
                origin,
                fingerprint,
            } => Some((origin.clone(), fingerprint.clone())),
            _ => None,
        })
    }

    /// Waits until the helper offers the presented certificate for approval.
    fn wait_for_rejection(&mut self, timeout: Duration) -> (String, String) {
        assert!(
            self.wait_for(timeout, |event| matches!(
                event,
                BrowserEvent::CertificateRejected { .. }
            )),
            "the certificate must be offered for approval"
        );
        self.rejection().expect("the rejection names its origin")
    }

    fn loaded_successfully(&self, url: &str) -> bool {
        self.events.iter().any(|event| loaded_page(event, url))
    }

    fn capabilities(&self) -> Option<Vec<String>> {
        self.events.iter().find_map(|event| match event {
            BrowserEvent::Ready { capabilities, .. } => Some(capabilities.clone()),
            _ => None,
        })
    }
}

/// How long the real engine may take to reach the event a test waits for.
const LOAD_TIMEOUT: Duration = Duration::from_secs(45);

// WebKit normalizes an origin-only URL to a document URL with a root path.
// Compare full parsed URLs so negative assertions also catch a successful load.
fn loaded_page(event: &BrowserEvent, expected: &str) -> bool {
    let expected = url::Url::parse(expected).expect("valid test page URL");
    matches!(event, BrowserEvent::LoadingFinished { url, success: true, .. }
        if url::Url::parse(url).is_ok_and(|actual| actual == expected))
}

#[test]
fn ready_declares_the_certificate_exception_capability() {
    let server = certificate_server("127.0.0.1", |_| page());
    let mut probe = Probe::spawn("cert-ready", true);
    probe.initialize(&server.url, &server.url);
    assert!(
        probe.wait_for(LOAD_TIMEOUT, |event| matches!(
            event,
            BrowserEvent::Ready { .. }
        )),
        "the helper never became ready"
    );
    let capabilities = probe.capabilities().expect("a Ready event");
    assert!(
        capabilities
            .iter()
            .any(|name| name.as_str() == capability::CERTIFICATE_EXCEPTION),
        "Ready must declare certificate_exception, got {capabilities:?}"
    );
}

#[test]
fn a_self_signed_certificate_is_rejected_without_the_connection_switch() {
    let server = certificate_server("127.0.0.1", |_| page());
    let mut probe = Probe::spawn("cert-reject", false);
    probe.initialize(&server.url, &server.url);
    assert!(
        probe.wait_for(LOAD_TIMEOUT, |event| matches!(
            event,
            BrowserEvent::LoadingFinished { success: false, .. }
        )),
        "the certificate must fail the load"
    );
    let (origin, fingerprint) = probe.rejection().expect("the certificate was reported");
    assert_eq!(origin, server.url);
    assert_eq!(fingerprint, CERTIFICATE_SHA256);
    assert!(!probe.loaded_successfully(&server.url));
    assert_eq!(server.requests(), 0, "no request may reach a rejected host");
}

#[test]
fn the_connection_switch_releases_its_saved_origin() {
    let server = certificate_server("127.0.0.1", |_| page());
    let mut probe = Probe::spawn("cert-switch", true);
    probe.initialize(&server.url, &server.url);
    assert!(
        probe.wait_for(LOAD_TIMEOUT, |event| matches!(
            event,
            BrowserEvent::LoadingFinished { success: true, .. }
        )),
        "the saved origin must load with the connection switch on"
    );
    assert!(probe.loaded_successfully(&server.url));
    assert!(
        probe.rejection().is_none(),
        "an allowed certificate is not reported as rejected"
    );
    assert!(server.requests() >= 1);
}

#[test]
fn another_host_stays_rejected_with_the_connection_switch() {
    let saved = certificate_server("127.0.0.1", |_| page());
    // Both names are in the certificate SAN. Isolate the host exception
    // from hostname mismatch errors, keeping separate request counters.
    let other = certificate_server("localhost", |_| page());
    let mut probe = Probe::spawn("cert-other-host", true);
    probe.initialize(&saved.url, &saved.url);
    assert!(
        probe.wait_for(LOAD_TIMEOUT, |event| loaded_page(event, &saved.url)),
        "the saved origin must load first"
    );
    assert!(saved.requests() > 0);
    probe.events.clear();
    probe.send(BrowserCommand::Navigate {
        url: other.url.clone(),
    });
    let finished = probe.wait_for(LOAD_TIMEOUT, |event| {
        matches!(
            event,
            BrowserEvent::LoadingFinished { url, .. }
                if url.trim_end_matches('/') == other.url
        )
    });
    assert_eq!(other.requests(), 0, "the other host received HTTP traffic");
    assert!(!probe.loaded_successfully(&other.url));
    let rejected = probe.events.iter().any(|event| {
        matches!(
            event,
            BrowserEvent::CertificateRejected { origin, fingerprint }
                if origin == &other.url && fingerprint == CERTIFICATE_SHA256
        )
    });
    assert!(
        finished && rejected,
        "expected TLS rejection and failed load: finished={finished}, rejected={rejected}, saved_requests={}, other_requests={}, blocked={}",
        saved.requests(),
        other.requests(),
        probe
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::ActionBlocked { .. }))
    );
}

#[test]
fn a_redirect_to_another_host_stays_rejected() {
    let other = certificate_server("127.0.0.2", |_| page());
    let target = other.url.clone();
    let entry = certificate_server("127.0.0.1", move |_| redirect(&target));
    let mut probe = Probe::spawn("cert-redirect", true);
    probe.initialize(&entry.url, &entry.url);
    assert!(
        probe.wait_for(Duration::from_secs(30), |event| matches!(
            event,
            BrowserEvent::CertificateRejected { origin, .. } if origin == &other.url
        )),
        "a redirect to another host must still be rejected"
    );
    assert!(!probe.loaded_successfully(&other.url));
    assert_eq!(other.requests(), 0);
}

#[test]
fn another_tls_port_on_the_same_host_is_blocked_before_the_handshake() {
    let saved = certificate_server("127.0.0.1", |_| page());
    let target = TcpListener::bind("127.0.0.1:0").expect("bind a second TLS port");
    target.set_nonblocking(true).expect("nonblocking");
    let mut probe = Probe::spawn("cert-port", true);
    probe.initialize(&saved.url, &saved.url);
    assert!(
        probe.wait_for(LOAD_TIMEOUT, |event| matches!(
            event,
            BrowserEvent::LoadingFinished { success: true, .. }
        )),
        "the saved origin must load first"
    );
    probe.send(BrowserCommand::Navigate {
        url: format!("https://127.0.0.1:{}/", target.local_addr().unwrap().port()),
    });
    assert!(
        probe.wait_for(Duration::from_secs(15), |event| matches!(
            event,
            BrowserEvent::ActionBlocked { action } if action.contains("TLS port")
        )),
        "a second TLS port on the same host must be blocked"
    );
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "the blocked navigation must not open a connection"
    );
    assert!(
        probe.rejection().is_none(),
        "a blocked navigation is not a certificate decision"
    );
}

#[test]
fn an_approved_certificate_retries_and_loads() {
    let server = certificate_server("127.0.0.1", |_| page());
    let mut probe = Probe::spawn("cert-trust", false);
    probe.initialize(&server.url, &server.url);
    let (origin, fingerprint) = probe.wait_for_rejection(LOAD_TIMEOUT);
    assert_eq!(origin, server.url);
    let approval = BrowserCommand::TrustCertificate {
        origin,
        fingerprint,
    };
    probe.send(approval.clone());
    assert!(
        probe.wait_for(LOAD_TIMEOUT, |event| loaded_page(event, &server.url)),
        "an approved certificate must load the page"
    );
    assert!(server.requests() >= 1);

    // A delayed duplicate must not reload an already committed document.
    probe.events.clear();
    probe.send(approval);
    probe.send(BrowserCommand::Ping { seq: 42 });
    assert!(probe.wait_for(LOAD_TIMEOUT, |event| matches!(
        event,
        BrowserEvent::Pong { seq: 42 }
    )));
    probe.observe(Duration::from_millis(500));
    assert!(
        !probe
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::LoadingStarted { .. }))
    );
}

#[test]
fn a_mismatched_fingerprint_is_never_released() {
    let server = certificate_server("127.0.0.1", |_| page());
    let mut probe = Probe::spawn("cert-mismatch", false);
    probe.initialize(&server.url, &server.url);
    let (origin, fingerprint) = probe.wait_for_rejection(LOAD_TIMEOUT);
    let mut altered = fingerprint.into_bytes();
    altered[0] = if altered[0] == b'0' { b'1' } else { b'0' };
    probe.send(BrowserCommand::TrustCertificate {
        origin,
        fingerprint: String::from_utf8(altered).expect("hex stays utf-8"),
    });
    probe.send(BrowserCommand::Ping { seq: 23 });
    assert!(
        probe.wait_for(Duration::from_secs(15), |event| matches!(
            event,
            BrowserEvent::Pong { seq: 23 }
        )),
        "the helper must still answer after the refused approval"
    );
    probe.observe(Duration::from_secs(2));
    assert!(!probe.loaded_successfully(&server.url));
    assert_eq!(server.requests(), 0);
}

#[test]
fn an_empty_uri_is_never_reported_as_a_navigation() {
    let server = certificate_server("127.0.0.1", |_| page());
    let mut probe = Probe::spawn("cert-empty-uri", false);
    probe.initialize(&server.url, &server.url);
    probe.wait_for_rejection(LOAD_TIMEOUT);
    probe.send(BrowserCommand::Ping { seq: 31 });
    assert!(
        probe.wait_for(Duration::from_secs(15), |event| matches!(
            event,
            BrowserEvent::Pong { seq: 31 }
        )),
        "the helper must answer while the view has no document"
    );
    probe.observe(Duration::from_millis(500));
    assert!(
        !probe
            .events
            .iter()
            .any(|event| matches!(event, BrowserEvent::UrlChanged { url } if url.is_empty())),
        "an empty active URI must not be reported as a navigation"
    );
}
